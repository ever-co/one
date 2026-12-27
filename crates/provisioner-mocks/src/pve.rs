//! A Proxmox VE API double (`https://<node>:8006/api2/json`) over TLS with a self-signed certificate
//! (the backend pins its SHA-256 fingerprint, PS §3.6): cluster resources, nodes, pools, clone, config,
//! power, snapshots, resize, disk moves, the guest agent (`ping`, `file-write`), VM firewall options and
//! rules, tasks, and the read-only cluster objects `verify()` probes (storage, SDN, security groups).
//! The token sees only the pool's VMs: anything else answers `403`, like the real role of PS §3.6.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::{Fault, lock, take_fault};

/// How the mock behaves.
#[derive(Debug, Clone)]
pub struct PveConfig {
    /// The token id it accepts (`user@realm!name`).
    pub token_id: String,
    /// The token secret it accepts.
    pub token_secret: String,
    /// Accept any `PVEAPIToken=<id>=<secret>` (an embedding test that cannot hand the backend this one).
    pub accept_any_token: bool,
    /// How many task-status polls answer `running` before `stopped`.
    pub task_polls: u32,
    /// How many agent pings fail after a start before the guest agent answers.
    pub agent_polls: u32,
    /// The pool the token may use.
    pub pool: String,
}

impl Default for PveConfig {
    fn default() -> Self {
        Self {
            token_id: "ever-one-provisioner@pve!worker".to_owned(),
            token_secret: "pve-mock-secret".to_owned(),
            accept_any_token: false,
            task_polls: 1,
            agent_polls: 1,
            pool: "ever-agents".to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct Vm {
    node: String,
    name: String,
    template: bool,
    pool: Option<String>,
    status: &'static str,
    config: BTreeMap<String, String>,
    snapshots: Vec<String>,
    agent_files: BTreeMap<String, String>,
    agent_wait: u32,
    lock: Option<String>,
    fw_options: BTreeMap<String, Value>,
    fw_rules: Vec<Value>,
}

#[derive(Debug, Clone)]
enum PveEffect {
    None,
    Create(u32, Box<Vm>),
    Status(u32, &'static str),
    Unlock(u32),
    Remove(u32),
}

#[derive(Debug)]
struct Task {
    polls_left: u32,
    effect: PveEffect,
}

#[derive(Debug, Default)]
struct PState {
    vms: BTreeMap<u32, Vm>,
    tasks: BTreeMap<String, Task>,
    counter: u64,
    requests: Vec<(String, String)>,
}

#[derive(Clone)]
struct Mock {
    config: Arc<PveConfig>,
    state: Arc<Mutex<PState>>,
    faults: Arc<Mutex<Vec<Fault>>>,
}

/// The running mock.
#[derive(Clone)]
pub struct PveMock {
    /// `https://127.0.0.1:<port>/api2/json`.
    pub base_url: String,
    /// The SHA-256 fingerprint of its certificate (`AB:CD:…`, as `openssl x509 -fingerprint` prints it).
    pub fingerprint: String,
    mock: Mock,
}

impl std::fmt::Debug for PveMock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PveMock")
            .field("base_url", &self.base_url)
            .finish()
    }
}

fn template(vmid: u32, name: &str, tags: &str) -> Vm {
    Vm {
        node: "node1".to_owned(),
        name: name.to_owned(),
        template: true,
        pool: Some("ever-agents".to_owned()),
        status: "stopped",
        config: BTreeMap::from([
            ("name".to_owned(), name.to_owned()),
            ("template".to_owned(), "1".to_owned()),
            ("tags".to_owned(), tags.to_owned()),
            (
                "scsi0".to_owned(),
                format!("ceph-vm:base-{vmid}-disk-0,size=40G"),
            ),
            ("cores".to_owned(), "2".to_owned()),
            ("memory".to_owned(), "2048".to_owned()),
        ]),
        snapshots: Vec::new(),
        agent_files: BTreeMap::new(),
        agent_wait: 0,
        lock: None,
        fw_options: BTreeMap::new(),
        fw_rules: Vec::new(),
    }
}

fn data(value: Value) -> Response {
    (StatusCode::OK, axum::Json(json!({ "data": value }))).into_response()
}

fn fail(status: u16, message: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        axum::Json(json!({ "data": Value::Null, "message": message })),
    )
        .into_response()
}

fn params(body: &Bytes) -> Map<String, Value> {
    // The API takes form or JSON bodies; the backend sends JSON.
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn s(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

impl Mock {
    fn task(
        &self,
        st: &mut PState,
        node: &str,
        kind: &str,
        vmid: u32,
        effect: PveEffect,
    ) -> String {
        st.counter += 1;
        let upid = format!(
            "UPID:{node}:{:08X}:00000000:6F000000:{kind}:{vmid}:{}:",
            st.counter, self.config.token_id
        );
        if self.config.task_polls == 0 {
            apply(st, effect, self.config.agent_polls);
            st.tasks.insert(
                upid.clone(),
                Task {
                    polls_left: 0,
                    effect: PveEffect::None,
                },
            );
        } else {
            st.tasks.insert(
                upid.clone(),
                Task {
                    polls_left: self.config.task_polls,
                    effect,
                },
            );
        }
        upid
    }

    /// The VM, if the token may see it (`403` otherwise, `404` when absent from the cluster).
    fn visible<'a>(&self, st: &'a mut PState, vmid: u32) -> Result<&'a mut Vm, Response> {
        let pool = self.config.pool.clone();
        match st.vms.get_mut(&vmid) {
            None => Err(fail(
                500,
                &format!("Configuration file 'nodes/node1/qemu-server/{vmid}.conf' does not exist"),
            )),
            Some(vm) if vm.pool.as_deref() != Some(pool.as_str()) => Err(fail(
                403,
                &format!("Permission check failed (/vms/{vmid}, VM.Audit)"),
            )),
            Some(vm) => Ok(vm),
        }
    }
}

fn apply(st: &mut PState, effect: PveEffect, agent_polls: u32) {
    match effect {
        PveEffect::None => {}
        PveEffect::Create(vmid, vm) => {
            st.vms.insert(vmid, *vm);
        }
        PveEffect::Status(vmid, status) => {
            if let Some(vm) = st.vms.get_mut(&vmid) {
                vm.status = status;
                vm.agent_wait = if status == "running" { agent_polls } else { 0 };
            }
        }
        PveEffect::Unlock(vmid) => {
            if let Some(vm) = st.vms.get_mut(&vmid) {
                vm.lock = None;
            }
        }
        PveEffect::Remove(vmid) => {
            st.vms.remove(&vmid);
        }
    }
}

impl PveMock {
    /// Starts the mock on `127.0.0.1:<free port>` over TLS.
    ///
    /// # Errors
    /// The socket cannot be bound or the certificate cannot be made.
    pub async fn spawn(config: PveConfig) -> std::io::Result<Self> {
        Self::spawn_on("127.0.0.1:0", config).await
    }

    /// Starts the mock on `addr` over TLS.
    ///
    /// # Errors
    /// The socket cannot be bound or the certificate cannot be made.
    pub async fn spawn_on(addr: &str, config: PveConfig) -> std::io::Result<Self> {
        let io = |e: String| std::io::Error::other(e);
        let key = rcgen::KeyPair::generate().map_err(|e| io(e.to_string()))?;
        let params =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .map_err(|e| io(e.to_string()))?;
        let cert = params.self_signed(&key).map_err(|e| io(e.to_string()))?;
        let der = cert.der().clone();
        let fingerprint = Sha256::digest(der.as_ref())
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| io(e.to_string()))?
            .with_no_client_auth()
            .with_single_cert(
                vec![der],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .map_err(|e| io(e.to_string()))?;
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let port = listener.local_addr()?.port();
        let pool = config.pool.clone();
        let mock = Mock {
            config: Arc::new(config),
            state: Arc::new(Mutex::new(PState::default())),
            faults: Arc::new(Mutex::new(Vec::new())),
        };
        {
            let mut st = lock(&mock.state);
            st.vms.insert(
                6901,
                template(
                    6901,
                    "ever-agent-base-2026-10",
                    "ever-agent;img-2026-10;channel-stable;runtime-present",
                ),
            );
            st.vms.insert(
                6902,
                template(
                    6902,
                    "ever-agent-base-2026-11",
                    "ever-agent;img-2026-11;channel-canary;runtime-present",
                ),
            );
            st.vms.insert(
                6903,
                template(
                    6903,
                    "ever-agent-base-2026-12",
                    "ever-agent;img-2026-12;channel-canary;runtime-pending",
                ),
            );
            let mut outside = template(8001, "minio-1", "storage");
            outside.template = false;
            outside.pool = None;
            "node2".clone_into(&mut outside.node);
            outside.status = "running";
            st.vms.insert(8001, outside);
            for vm in st.vms.values_mut() {
                if vm.pool.is_some() {
                    vm.pool = Some(pool.clone());
                }
            }
        }
        let router = router(mock.clone());
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let (acceptor, router) = (acceptor.clone(), router.clone());
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let service = hyper::service::service_fn(
                        move |request: hyper::Request<hyper::body::Incoming>| {
                            let mut router = router.clone();
                            async move {
                                let response = tower::Service::call(
                                    &mut router,
                                    request.map(axum::body::Body::new),
                                )
                                .await;
                                Ok::<_, Infallible>(response.unwrap_or_else(|never| match never {}))
                            }
                        },
                    );
                    let _ = hyper_util::server::conn::auto::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                    .await;
                });
            }
        });
        Ok(Self {
            base_url: format!("https://127.0.0.1:{port}/api2/json"),
            fingerprint,
            mock,
        })
    }

    /// The token id it accepts.
    #[must_use]
    pub fn token_id(&self) -> &str {
        &self.mock.config.token_id
    }

    /// The token secret it accepts.
    #[must_use]
    pub fn token_secret(&self) -> &str {
        &self.mock.config.token_secret
    }

    /// Queues a fault.
    pub fn inject(&self, fault: Fault) {
        lock(&self.mock.faults).push(fault);
    }

    /// A VM's config (any VM; for assertions).
    #[must_use]
    pub fn config_of(&self, vmid: u32) -> Option<BTreeMap<String, String>> {
        lock(&self.mock.state)
            .vms
            .get(&vmid)
            .map(|v| v.config.clone())
    }

    /// A VM's status.
    #[must_use]
    pub fn status_of(&self, vmid: u32) -> Option<String> {
        lock(&self.mock.state)
            .vms
            .get(&vmid)
            .map(|v| v.status.to_owned())
    }

    /// The files the guest agent wrote into a VM.
    #[must_use]
    pub fn agent_files(&self, vmid: u32) -> BTreeMap<String, String> {
        lock(&self.mock.state)
            .vms
            .get(&vmid)
            .map(|v| v.agent_files.clone())
            .unwrap_or_default()
    }

    /// A VM's firewall options and rules.
    #[must_use]
    pub fn firewall_of(&self, vmid: u32) -> Option<(BTreeMap<String, Value>, Vec<Value>)> {
        lock(&self.mock.state)
            .vms
            .get(&vmid)
            .map(|v| (v.fw_options.clone(), v.fw_rules.clone()))
    }

    /// Every VMID in the cluster.
    #[must_use]
    pub fn vmids(&self) -> Vec<u32> {
        lock(&self.mock.state).vms.keys().copied().collect()
    }

    /// Every request (`METHOD`, path) so far.
    #[must_use]
    pub fn requests(&self) -> Vec<(String, String)> {
        lock(&self.mock.state).requests.clone()
    }
}

fn router(mock: Mock) -> Router {
    let q = "/api2/json";
    Router::new()
        .route(&format!("{q}/version"), get(version))
        .route(&format!("{q}/cluster/resources"), get(resources))
        .route(&format!("{q}/nodes"), get(nodes))
        .route(&format!("{q}/pools"), get(pools))
        .route(&format!("{q}/storage"), get(storage))
        .route(&format!("{q}/cluster/sdn/zones"), get(zones))
        .route(&format!("{q}/cluster/sdn/vnets"), get(vnets))
        .route(&format!("{q}/cluster/firewall/groups"), get(groups))
        .route(&format!("{q}/cluster/firewall/options"), get(dc_firewall))
        .route(
            &format!("{q}/nodes/{{node}}/tasks/{{upid}}/status"),
            get(task_status),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}"),
            delete(destroy),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/clone"),
            post(clone),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/config"),
            get(get_config).post(set_config).put(set_config_sync),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/status/current"),
            get(status_current),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/status/{{verb}}"),
            post(power),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/snapshot"),
            post(snapshot),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/snapshot/{{name}}"),
            delete(delete_snapshot),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/snapshot/{{name}}/rollback"),
            post(rollback),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/resize"),
            axum::routing::put(resize),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/move_disk"),
            post(move_disk),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/agent/ping"),
            post(agent_ping),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/agent/file-write"),
            post(agent_write),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/firewall/options"),
            get(fw_options).put(set_fw_options),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/firewall/rules"),
            get(fw_rules).post(add_fw_rule),
        )
        .route(
            &format!("{q}/nodes/{{node}}/qemu/{{vmid}}/firewall/rules/{{pos}}"),
            delete(delete_fw_rule),
        )
        .layer(middleware::from_fn_with_state(mock.clone(), gate))
        .with_state(mock)
}

async fn gate(State(mock): State<Mock>, request: Request, next: Next) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    lock(&mock.state)
        .requests
        .push((method.clone(), path.clone()));
    let want = format!(
        "PVEAPIToken={}={}",
        mock.config.token_id, mock.config.token_secret
    );
    let auth = request
        .headers()
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let any = mock.config.accept_any_token
        && auth.starts_with("PVEAPIToken=")
        && auth.len() > "PVEAPIToken=".len();
    if !any && auth != want {
        return fail(401, "authentication failure");
    }
    if let Some(f) = take_fault(&mock.faults, &method, &path) {
        let mut response = fail(f.status, &f.message);
        if let Some(s) = f.retry_after
            && let Ok(v) = axum::http::HeaderValue::from_str(&s.to_string())
        {
            response.headers_mut().insert("Retry-After", v);
        }
        return response;
    }
    next.run(request).await
}

type Q = Query<BTreeMap<String, String>>;

async fn version() -> Response {
    data(json!({ "version": "9.2.1", "release": "9.2", "repoid": "mock" }))
}

fn resource_row(vmid: u32, vm: &Vm) -> Value {
    json!({ "id": format!("qemu/{vmid}"), "type": "qemu", "vmid": vmid, "node": vm.node, "name": vm.name,
            "status": vm.status, "template": u8::from(vm.template), "pool": vm.pool, "tags": vm.config.get("tags"),
            "maxmem": vm.config.get("memory").and_then(|m| m.parse::<u64>().ok()).unwrap_or(2048) * 1024 * 1024,
            "maxcpu": vm.config.get("cores").and_then(|c| c.parse::<u64>().ok()).unwrap_or(1), "lock": vm.lock })
}

async fn resources(State(mock): State<Mock>, Query(q): Q) -> Response {
    let st = lock(&mock.state);
    if q.get("type").is_some_and(|t| t != "vm") {
        return data(json!([]));
    }
    let rows: Vec<Value> = st
        .vms
        .iter()
        .filter(|(_, vm)| vm.pool.as_deref() == Some(mock.config.pool.as_str()))
        .map(|(id, vm)| resource_row(*id, vm))
        .collect();
    data(Value::Array(rows))
}

async fn nodes(State(mock): State<Mock>) -> Response {
    let st = lock(&mock.state);
    let gb = 1024_u64 * 1024 * 1024;
    let rows: Vec<Value> = ["node1", "node2", "node3"]
        .iter()
        .map(|n| {
            let used: u64 = st
                .vms
                .values()
                .filter(|v| v.node == *n && v.status == "running")
                .map(|v| v.config.get("memory").and_then(|m| m.parse::<u64>().ok()).unwrap_or(0) * 1024 * 1024)
                .sum();
            json!({ "node": n, "status": "online", "maxmem": 128 * gb, "mem": 32 * gb + used, "maxcpu": 32, "cpu": 0.1 })
        })
        .collect();
    data(Value::Array(rows))
}

async fn pools(State(mock): State<Mock>, Query(q): Q) -> Response {
    let st = lock(&mock.state);
    let pool = mock.config.pool.clone();
    if q.get("poolid").is_some_and(|p| *p != pool) {
        return fail(403, "Permission check failed (/pool, Pool.Audit)");
    }
    let members: Vec<Value> = st
        .vms
        .iter()
        .filter(|(_, vm)| vm.pool.as_deref() == Some(pool.as_str()))
        .map(|(id, vm)| resource_row(*id, vm))
        .collect();
    data(json!([{ "poolid": pool, "members": members }]))
}

async fn storage() -> Response {
    data(json!([{ "storage": "ceph-vm", "type": "rbd", "content": "images,rootdir" }]))
}

async fn zones() -> Response {
    data(json!([{ "zone": "evagent", "type": "simple" }]))
}

async fn vnets() -> Response {
    data(json!([{ "vnet": "evagnt0", "zone": "evagent" }]))
}

async fn dc_firewall() -> Response {
    data(json!({ "enable": 1, "policy_in": "DROP", "policy_out": "ACCEPT" }))
}

async fn groups() -> Response {
    data(json!([{ "group": "ever-agent", "comment": "agent VMs: no LAN, internet ports only" }]))
}

async fn task_status(
    State(mock): State<Mock>,
    Path((_node, upid)): Path<(String, String)>,
) -> Response {
    let mut st = lock(&mock.state);
    let Some(task) = st.tasks.get_mut(&upid) else {
        return fail(500, "no such task");
    };
    let mut fire = None;
    if task.polls_left > 0 {
        task.polls_left -= 1;
        if task.polls_left == 0 {
            fire = Some(std::mem::replace(&mut task.effect, PveEffect::None));
        }
    }
    let running = task.polls_left > 0;
    if let Some(effect) = fire {
        apply(&mut st, effect, mock.config.agent_polls);
    }
    if running {
        data(json!({ "status": "running", "upid": upid }))
    } else {
        data(json!({ "status": "stopped", "exitstatus": "OK", "upid": upid }))
    }
}

async fn clone(
    State(mock): State<Mock>,
    Path((node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    let source = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm.clone(),
        Err(r) => return r,
    };
    let Some(newid) = p
        .get("newid")
        .and_then(|v| v.as_u64().or_else(|| s(v).parse().ok()))
    else {
        return fail(400, "parameter verification failed: newid");
    };
    let Ok(newid) = u32::try_from(newid) else {
        return fail(400, "parameter verification failed: newid");
    };
    if st.vms.contains_key(&newid) {
        return fail(
            500,
            &format!("unable to create VM {newid}: config file already exists"),
        );
    }
    if p.get("pool").map(s).as_deref() != Some(mock.config.pool.as_str()) {
        return fail(403, "Permission check failed (/vms/<new>, VM.Allocate)");
    }
    let mut vm = source.clone();
    vm.template = false;
    vm.name = p.get("name").map_or_else(|| format!("vm{newid}"), s);
    vm.node = p
        .get("target")
        .map(s)
        .filter(|t| !t.is_empty())
        .unwrap_or(node.clone());
    vm.config.remove("template");
    vm.config.insert("name".to_owned(), vm.name.clone());
    // `qm clone --description` sets the new VM's description (the provisioner's idem marker).
    match p.get("description").map(s) {
        Some(d) => vm.config.insert("description".to_owned(), d),
        None => vm.config.remove("description"),
    };
    vm.config.insert(
        "scsi0".to_owned(),
        format!("ceph-vm:vm-{newid}-disk-0,size=40G"),
    );
    vm.snapshots.clear();
    vm.status = "stopped";
    // The VM exists (locked) while the clone task runs, like the real cluster.
    let mut locked = vm.clone();
    locked.lock = Some("clone".to_owned());
    st.vms.insert(newid, locked);
    vm.lock = None;
    let upid = mock.task(
        &mut st,
        &node,
        "qmclone",
        vmid,
        PveEffect::Create(newid, Box::new(vm)),
    );
    data(json!(upid))
}

async fn get_config(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
) -> Response {
    let mut st = lock(&mock.state);
    match mock.visible(&mut st, vmid) {
        Ok(vm) => {
            let mut c: Map<String, Value> = vm
                .config
                .iter()
                .map(|(k, v)| (k.clone(), json!(v)))
                .collect();
            c.insert("digest".to_owned(), json!("mockdigest"));
            data(Value::Object(c))
        }
        Err(r) => r,
    }
}

fn apply_config(vm: &mut Vm, vmid: u32, p: &Map<String, Value>) -> Result<(), Response> {
    if vm.lock.is_some() {
        return Err(fail(
            500,
            &format!(
                "VM {vmid} is locked ({})",
                vm.lock.clone().unwrap_or_default()
            ),
        ));
    }
    if let Some(del) = p.get("delete") {
        for key in s(del).split(',').map(str::trim).filter(|k| !k.is_empty()) {
            if let Some(old) = vm.config.remove(key)
                && key.starts_with("scsi")
            {
                vm.config.insert("unused0".to_owned(), old);
            }
        }
    }
    for (k, v) in p {
        if k == "delete" || k == "digest" {
            continue;
        }
        let mut value = s(v);
        if k.starts_with("scsi") && !vm.config.contains_key(k) {
            // `<storage>:<size>,…` allocates a new disk.
            if let Some((storage, rest)) = value.split_once(':')
                && let Some(size) = rest.split(',').next().and_then(|n| n.parse::<u32>().ok())
            {
                let opts = rest
                    .split_once(',')
                    .map(|(_, o)| format!(",{o}"))
                    .unwrap_or_default();
                value = format!("{storage}:vm-{vmid}-disk-1{opts},size={size}G");
            }
        }
        vm.config.insert(k.clone(), value);
    }
    if let Some(name) = vm.config.get("name") {
        vm.name.clone_from(name);
    }
    Ok(())
}

async fn set_config(
    State(mock): State<Mock>,
    Path((node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    if let Err(r) = apply_config(vm, vmid, &p) {
        return r;
    }
    let upid = mock.task(&mut st, &node, "qmconfig", vmid, PveEffect::None);
    data(json!(upid))
}

async fn set_config_sync(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    match apply_config(vm, vmid, &p) {
        Ok(()) => data(Value::Null),
        Err(r) => r,
    }
}

async fn status_current(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
) -> Response {
    let mut st = lock(&mock.state);
    match mock.visible(&mut st, vmid) {
        Ok(vm) => data(
            json!({ "vmid": vmid, "name": vm.name, "status": vm.status, "qmpstatus": vm.status,
            "lock": vm.lock, "agent": 1, "template": u8::from(vm.template), "tags": vm.config.get("tags") }),
        ),
        Err(r) => r,
    }
}

async fn power(
    State(mock): State<Mock>,
    Path((node, vmid, verb)): Path<(String, u32, String)>,
) -> Response {
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    if let Some(l) = &vm.lock {
        return fail(500, &format!("VM {vmid} is locked ({l})"));
    }
    if vm.template {
        return fail(500, "you can't start a vm if it's a template");
    }
    let (kind, status) = match verb.as_str() {
        "start" => ("qmstart", "running"),
        "shutdown" => ("qmshutdown", "stopped"),
        "stop" => ("qmstop", "stopped"),
        _ => return fail(501, "Method not implemented"),
    };
    let upid = mock.task(&mut st, &node, kind, vmid, PveEffect::Status(vmid, status));
    data(json!(upid))
}

async fn destroy(State(mock): State<Mock>, Path((node, vmid)): Path<(String, u32)>) -> Response {
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    if vm.config.get("protection").map(String::as_str) == Some("1") {
        return fail(500, "can't remove VM - protection mode enabled");
    }
    if vm.status == "running" {
        return fail(500, &format!("VM {vmid} is running - destroy failed"));
    }
    vm.lock = Some("destroyed".to_owned());
    let upid = mock.task(&mut st, &node, "qmdestroy", vmid, PveEffect::Remove(vmid));
    data(json!(upid))
}

async fn snapshot(
    State(mock): State<Mock>,
    Path((node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    let name = p.get("snapname").map(s).unwrap_or_default();
    if name.is_empty() {
        return fail(400, "parameter verification failed: snapname");
    }
    if vm.snapshots.contains(&name) {
        return fail(500, &format!("snapshot name '{name}' already used"));
    }
    vm.snapshots.push(name);
    let upid = mock.task(&mut st, &node, "qmsnapshot", vmid, PveEffect::None);
    data(json!(upid))
}

async fn delete_snapshot(
    State(mock): State<Mock>,
    Path((node, vmid, name)): Path<(String, u32, String)>,
) -> Response {
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    if !vm.snapshots.contains(&name) {
        return fail(500, &format!("snapshot '{name}' does not exist"));
    }
    vm.snapshots.retain(|n| *n != name);
    let upid = mock.task(&mut st, &node, "qmdelsnapshot", vmid, PveEffect::None);
    data(json!(upid))
}

async fn rollback(
    State(mock): State<Mock>,
    Path((node, vmid, name)): Path<(String, u32, String)>,
) -> Response {
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    if !vm.snapshots.contains(&name) {
        return fail(500, &format!("snapshot '{name}' does not exist"));
    }
    let upid = mock.task(&mut st, &node, "qmrollback", vmid, PveEffect::Unlock(vmid));
    data(json!(upid))
}

async fn resize(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    let disk = p.get("disk").map(s).unwrap_or_default();
    let size = p.get("size").map(s).unwrap_or_default();
    let Some(current) = vm.config.get(&disk).cloned() else {
        return fail(500, &format!("disk '{disk}' does not exist"));
    };
    let have: u32 = current
        .split(',')
        .find_map(|o| o.strip_prefix("size="))
        .and_then(|v| v.trim_end_matches('G').parse().ok())
        .unwrap_or(0);
    let want: u32 = size
        .trim_end_matches('G')
        .trim_start_matches('+')
        .parse()
        .unwrap_or(0);
    let want = if size.starts_with('+') {
        have + want
    } else {
        want
    };
    if want < have {
        return fail(500, "shrinking disks is not supported");
    }
    let updated: Vec<String> = current
        .split(',')
        .map(|o| {
            if o.starts_with("size=") {
                format!("size={want}G")
            } else {
                o.to_owned()
            }
        })
        .collect();
    vm.config.insert(disk, updated.join(","));
    data(Value::Null)
}

async fn move_disk(
    State(mock): State<Mock>,
    Path((node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    let disk = p.get("disk").map(s).unwrap_or_default();
    let target: Option<u32> = p
        .get("target-vmid")
        .and_then(|v| v.as_u64().or_else(|| s(v).parse().ok()))
        .and_then(|v| u32::try_from(v).ok());
    let target_disk = p.get("target-disk").map_or_else(|| disk.clone(), s);
    let value = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm.config.remove(&disk),
        Err(r) => return r,
    };
    let Some(value) = value else {
        return fail(500, &format!("disk '{disk}' does not exist"));
    };
    let Some(target) = target else {
        return fail(400, "parameter verification failed: target-vmid");
    };
    match mock.visible(&mut st, target) {
        Ok(vm) => {
            vm.config.insert(target_disk, value);
        }
        Err(r) => return r,
    }
    let upid = mock.task(&mut st, &node, "qmmove", vmid, PveEffect::None);
    data(json!(upid))
}

async fn agent_ping(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
) -> Response {
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    if vm.status != "running" {
        return fail(500, &format!("VM {vmid} is not running"));
    }
    if vm.agent_wait > 0 {
        vm.agent_wait -= 1;
        return fail(500, "QEMU guest agent is not running");
    }
    data(json!({ "result": {} }))
}

async fn agent_write(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    let vm = match mock.visible(&mut st, vmid) {
        Ok(vm) => vm,
        Err(r) => return r,
    };
    if vm.status != "running" || vm.agent_wait > 0 {
        return fail(500, "QEMU guest agent is not running");
    }
    let (Some(file), Some(content)) = (p.get("file").map(s), p.get("content").map(s)) else {
        return fail(400, "parameter verification failed: file, content");
    };
    vm.agent_files.insert(file, content);
    data(Value::Null)
}

async fn fw_options(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
) -> Response {
    let mut st = lock(&mock.state);
    match mock.visible(&mut st, vmid) {
        Ok(vm) => data(Value::Object(vm.fw_options.clone().into_iter().collect())),
        Err(r) => r,
    }
}

async fn set_fw_options(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    match mock.visible(&mut st, vmid) {
        Ok(vm) => {
            for (k, v) in p {
                vm.fw_options.insert(k, v);
            }
            data(Value::Null)
        }
        Err(r) => r,
    }
}

async fn fw_rules(State(mock): State<Mock>, Path((_node, vmid)): Path<(String, u32)>) -> Response {
    let mut st = lock(&mock.state);
    match mock.visible(&mut st, vmid) {
        Ok(vm) => {
            let rules: Vec<Value> = vm
                .fw_rules
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let mut r = r.clone();
                    r["pos"] = json!(i);
                    r
                })
                .collect();
            data(Value::Array(rules))
        }
        Err(r) => r,
    }
}

async fn add_fw_rule(
    State(mock): State<Mock>,
    Path((_node, vmid)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    let p = params(&body);
    let mut st = lock(&mock.state);
    match mock.visible(&mut st, vmid) {
        Ok(vm) => {
            vm.fw_rules.insert(0, Value::Object(p));
            data(Value::Null)
        }
        Err(r) => r,
    }
}

async fn delete_fw_rule(
    State(mock): State<Mock>,
    Path((_node, vmid, pos)): Path<(String, u32, usize)>,
) -> Response {
    let mut st = lock(&mock.state);
    match mock.visible(&mut st, vmid) {
        Ok(vm) if pos < vm.fw_rules.len() => {
            vm.fw_rules.remove(pos);
            data(Value::Null)
        }
        Ok(_) => fail(500, "no rule at that position"),
        Err(r) => r,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{PveConfig, PveMock};

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap()
    }

    async fn call(
        mock: &PveMock,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = client()
            .request(method, format!("{}{path}", mock.base_url))
            .header(
                "authorization",
                format!("PVEAPIToken={}={}", mock.token_id(), mock.token_secret()),
            );
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn clone_start_write_and_the_pool_boundary() {
        let mock = PveMock::spawn(PveConfig::default()).await.unwrap();
        assert_eq!(mock.fingerprint.len(), 95, "SHA-256, colon separated");
        let (s, b) = call(
            &mock,
            reqwest::Method::POST,
            "/nodes/node1/qemu/6901/clone",
            Some(json!({ "newid": 7001, "name": "ag-1", "pool": "ever-agents", "full": 1 })),
        )
        .await;
        assert_eq!(s, 200, "{b}");
        let upid = b["data"].as_str().unwrap().to_owned();
        let (_, t) = call(
            &mock,
            reqwest::Method::GET,
            &format!("/nodes/node1/tasks/{upid}/status"),
            None,
        )
        .await;
        assert_eq!(t["data"]["status"], "stopped");
        let (s, _) = call(
            &mock,
            reqwest::Method::POST,
            "/nodes/node1/qemu/7001/status/start",
            None,
        )
        .await;
        assert_eq!(s, 200);
        let (s, _) = call(
            &mock,
            reqwest::Method::GET,
            "/nodes/node2/qemu/8001/config",
            None,
        )
        .await;
        assert_eq!(s, 403, "outside the pool");
        let r = client()
            .get(format!("{}/version", mock.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "a token is required");
    }
}
