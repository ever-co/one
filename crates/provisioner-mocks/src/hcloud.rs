//! A Hetzner Cloud API v1 double (`https://api.hetzner.cloud/v1`): servers, volumes, snapshots,
//! firewalls (label-selector application included), SSH keys, placement groups, actions, server types,
//! datacenters, locations and pricing — the calls of provisioning spec §3.5.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

use crate::{Fault, labels_of, lock, now_rfc3339, selector_matches, take_fault};

/// How the mock behaves.
#[derive(Debug, Clone)]
pub struct HcloudConfig {
    /// The bearer token it accepts.
    pub token: String,
    /// Accept any non-empty bearer token (an embedding test that cannot hand the backend this one).
    pub accept_any_token: bool,
    /// How many `GET /actions/{id}` answer `running` before `success`.
    pub action_polls: u32,
    /// The project's server limit (`resource_limit_exceeded` beyond).
    pub server_limit: usize,
    /// Seed `ever-agent-base` snapshots (2026.10 stable, 2026.11 canary, a `runtime=pending` one).
    pub seed_images: bool,
}

impl Default for HcloudConfig {
    fn default() -> Self {
        Self {
            token: "hcloud-mock-token".to_owned(),
            accept_any_token: false,
            action_polls: 1,
            server_limit: 50,
            seed_images: true,
        }
    }
}

#[derive(Debug, Clone)]
enum Effect {
    None,
    ServerStatus(u64, &'static str),
    RemoveServer(u64),
    ImageAvailable(u64),
}

#[derive(Debug)]
struct ActionRow {
    body: Value,
    polls_left: u32,
    effect: Effect,
}

#[derive(Debug, Default)]
struct HState {
    next_id: u64,
    servers: BTreeMap<u64, Value>,
    volumes: BTreeMap<u64, Value>,
    images: BTreeMap<u64, Value>,
    firewalls: BTreeMap<u64, Value>,
    ssh_keys: BTreeMap<u64, Value>,
    placement_groups: BTreeMap<u64, Value>,
    actions: BTreeMap<u64, ActionRow>,
    requests: Vec<(String, String)>,
    /// Servers the listing leaves out while a GET still finds them (a listing read a moment
    /// before they were created).
    unlisted: BTreeSet<u64>,
}

impl HState {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

#[derive(Clone)]
struct Mock {
    config: Arc<HcloudConfig>,
    state: Arc<Mutex<HState>>,
    faults: Arc<Mutex<Vec<Fault>>>,
}

/// The running mock.
#[derive(Clone)]
pub struct HcloudMock {
    /// `http://127.0.0.1:<port>/v1`.
    pub base_url: String,
    mock: Mock,
}

impl std::fmt::Debug for HcloudMock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HcloudMock")
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// The server types the mock offers (PS §9.1 sizes), with EUR prices per location.
fn server_types() -> Value {
    let t = |id: u64, name: &str, cores: u64, mem: f64, disk: u64, cpu: &str, hourly: &str| {
        let prices: Vec<Value> = ["fsn1", "nbg1", "hel1", "ash", "hil"]
            .iter()
            .map(|loc| {
                json!({ "location": loc, "price_hourly": { "net": hourly, "gross": hourly },
                        "price_monthly": { "net": "0", "gross": "0" } })
            })
            .collect();
        json!({ "id": id, "name": name, "cores": cores, "memory": mem, "disk": disk, "cpu_type": cpu,
                "architecture": "x86", "deprecated": false, "prices": prices })
    };
    json!([
        t(1, "cx22", 2, 4.0, 40, "shared", "0.0060"),
        t(2, "cpx31", 4, 8.0, 160, "shared", "0.0242"),
        t(3, "ccx23", 4, 16.0, 160, "dedicated", "0.0484"),
        t(4, "ccx33", 8, 32.0, 240, "dedicated", "0.0960"),
    ])
}

fn datacenters() -> Value {
    let dc = |id: u64, name: &str, loc: &str, zone: &str, available: Value| {
        json!({ "id": id, "name": name, "location": { "name": loc, "network_zone": zone },
                "server_types": { "supported": [1, 2, 3, 4], "available": available, "available_for_migration": [1, 2, 3, 4] } })
    };
    json!([
        dc(1, "fsn1-dc14", "fsn1", "eu-central", json!([1, 2, 3, 4])),
        dc(2, "nbg1-dc3", "nbg1", "eu-central", json!([1, 2, 3, 4])),
        dc(3, "hel1-dc2", "hel1", "eu-central", json!([1, 2, 3])),
        dc(4, "ash-dc1", "ash", "us-east", json!([1, 2])),
        dc(5, "hil-dc1", "hil", "us-west", json!([1, 2])),
    ])
}

fn error(status: u16, code: &str, message: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        axum::Json(json!({ "error": { "code": code, "message": message, "details": {} } })),
    )
        .into_response()
}

fn ok(status: StatusCode, body: Value) -> Response {
    (status, axum::Json(body)).into_response()
}

fn page(items: Vec<Value>, key: &str, q: &BTreeMap<String, String>) -> Value {
    let per_page: usize = q
        .get("per_page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(25)
        .clamp(1, 50);
    let page: usize = q
        .get("page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    let total = items.len();
    let last = total.div_ceil(per_page).max(1);
    let slice: Vec<Value> = items
        .into_iter()
        .skip((page - 1) * per_page)
        .take(per_page)
        .collect();
    let next = if page < last {
        json!(page + 1)
    } else {
        Value::Null
    };
    json!({ key: slice, "meta": { "pagination": { "page": page, "per_page": per_page, "previous_page": if page > 1 { json!(page - 1) } else { Value::Null },
        "next_page": next, "last_page": last, "total_entries": total } } })
}

fn filtered(map: &BTreeMap<u64, Value>, q: &BTreeMap<String, String>) -> Vec<Value> {
    map.values()
        .filter(|v| {
            q.get("label_selector")
                .is_none_or(|s| selector_matches(s, &labels_of(v.get("labels"))))
        })
        .filter(|v| {
            q.get("name")
                .is_none_or(|n| v.get("name").and_then(Value::as_str) == Some(n))
        })
        .cloned()
        .collect()
}

impl Mock {
    fn action(&self, st: &mut HState, command: &str, resources: Value, effect: Effect) -> Value {
        let id = st.id();
        let polls = self.config.action_polls;
        let body = json!({ "id": id, "command": command, "status": if polls == 0 { "success" } else { "running" },
            "progress": if polls == 0 { 100 } else { 0 }, "started": now_rfc3339(), "finished": Value::Null,
            "resources": resources, "error": Value::Null });
        if polls == 0 {
            apply(st, &effect);
        }
        st.actions.insert(
            id,
            ActionRow {
                body: body.clone(),
                polls_left: polls,
                effect,
            },
        );
        body
    }

    /// The server as GET answers it: firewalls applied by selector or directly.
    fn render_server(st: &HState, server: &Value) -> Value {
        let mut s = server.clone();
        let id = s["id"].as_u64().unwrap_or_default();
        let labels = labels_of(s.get("labels"));
        let firewalls: Vec<Value> = st
            .firewalls
            .values()
            .filter(|fw| {
                fw["applied_to"].as_array().is_some_and(|a| {
                    a.iter().any(|t| match t["type"].as_str() {
                        Some("server") => t["server"]["id"].as_u64() == Some(id),
                        Some("label_selector") => t["label_selector"]["selector"]
                            .as_str()
                            .is_some_and(|sel| selector_matches(sel, &labels)),
                        _ => false,
                    })
                })
            })
            .map(|fw| json!({ "id": fw["id"], "status": "applied" }))
            .collect();
        s["public_net"]["firewalls"] = Value::Array(firewalls);
        s.as_object_mut().map(|o| o.remove("user_data"));
        s
    }
}

fn apply(st: &mut HState, effect: &Effect) {
    match effect {
        Effect::None => {}
        Effect::ServerStatus(id, status) => {
            if let Some(s) = st.servers.get_mut(id) {
                s["status"] = json!(status);
            }
        }
        Effect::RemoveServer(id) => {
            if let Some(server) = st.servers.remove(id) {
                for v in st.volumes.values_mut() {
                    if v["server"].as_u64() == Some(*id) {
                        v["server"] = Value::Null;
                    }
                }
                if let Some(pg) = server["placement_group"]["id"].as_u64()
                    && let Some(g) = st.placement_groups.get_mut(&pg)
                    && let Some(list) = g["servers"].as_array_mut()
                {
                    list.retain(|s| s.as_u64() != Some(*id));
                }
            }
        }
        Effect::ImageAvailable(id) => {
            if let Some(i) = st.images.get_mut(id) {
                i["status"] = json!("available");
            }
        }
    }
}

impl HcloudMock {
    /// Starts the mock on `127.0.0.1:<free port>`.
    ///
    /// # Errors
    /// The socket cannot be bound.
    pub async fn spawn(config: HcloudConfig) -> std::io::Result<Self> {
        Self::spawn_on("127.0.0.1:0", config).await
    }

    /// Starts the mock on `addr`.
    ///
    /// # Errors
    /// The socket cannot be bound.
    pub async fn spawn_on(addr: &str, config: HcloudConfig) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let port = listener.local_addr()?.port();
        let mock = Mock {
            config: Arc::new(config),
            state: Arc::new(Mutex::new(HState {
                next_id: 1000,
                ..HState::default()
            })),
            faults: Arc::new(Mutex::new(Vec::new())),
        };
        if mock.config.seed_images {
            let mut st = lock(&mock.state);
            for (version, channel, runtime, created) in [
                ("2026.10", "stable", "present", "2026-10-01T03:00:00Z"),
                ("2026.11", "canary", "present", "2026-11-01T03:00:00Z"),
                ("2026.12", "canary", "pending", "2026-12-01T03:00:00Z"),
            ] {
                let id = st.id();
                st.images.insert(id, json!({ "id": id, "type": "snapshot", "status": "available",
                    "description": format!("ever-agent-base-{version}"), "created": created,
                    "image_size": 4.2, "disk_size": 40,
                    "labels": { "one.ever.co/role": "agent-image", "one.ever.co/image-family": "ever-agent-base",
                                "one.ever.co/image-version": version, "one.ever.co/channel": channel,
                                "one.ever.co/runtime": runtime } }));
            }
        }
        let router = router(mock.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            mock,
        })
    }

    /// The token it accepts.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.mock.config.token
    }

    /// Queues a fault.
    pub fn inject(&self, fault: Fault) {
        lock(&self.mock.faults).push(fault);
    }

    /// Every server as GET answers it, plus its `user_data` (for assertions).
    #[must_use]
    pub fn servers(&self) -> Vec<Value> {
        let st = lock(&self.mock.state);
        st.servers
            .values()
            .map(|s| {
                let mut rendered = Mock::render_server(&st, s);
                rendered["user_data"] = s["user_data"].clone();
                rendered
            })
            .collect()
    }

    /// Every volume.
    #[must_use]
    pub fn volumes(&self) -> Vec<Value> {
        lock(&self.mock.state).volumes.values().cloned().collect()
    }

    /// Every image.
    #[must_use]
    pub fn images(&self) -> Vec<Value> {
        lock(&self.mock.state).images.values().cloned().collect()
    }

    /// Every firewall.
    #[must_use]
    pub fn firewalls(&self) -> Vec<Value> {
        lock(&self.mock.state).firewalls.values().cloned().collect()
    }

    /// Every placement group.
    #[must_use]
    pub fn placement_groups(&self) -> Vec<Value> {
        lock(&self.mock.state)
            .placement_groups
            .values()
            .cloned()
            .collect()
    }

    /// Every SSH key.
    #[must_use]
    pub fn ssh_keys(&self) -> Vec<Value> {
        lock(&self.mock.state).ssh_keys.values().cloned().collect()
    }

    /// Every request (`METHOD`, path) so far.
    #[must_use]
    pub fn requests(&self) -> Vec<(String, String)> {
        lock(&self.mock.state).requests.clone()
    }

    /// Sets a server's status as if the provider changed it (an unexpected stop).
    pub fn set_server_status(&self, id: u64, status: &str) {
        if let Some(s) = lock(&self.mock.state).servers.get_mut(&id) {
            s["status"] = json!(status);
        }
    }

    /// Leaves a server out of the listing (`listed: false`) while a GET still finds it: a listing
    /// read just before the server was created.
    pub fn set_server_listed(&self, id: u64, listed: bool) {
        let mut st = lock(&self.mock.state);
        if listed {
            st.unlisted.remove(&id);
        } else {
            st.unlisted.insert(id);
        }
    }
}

fn router(mock: Mock) -> Router {
    Router::new()
        .route("/v1/locations", get(locations))
        .route("/v1/datacenters", get(dcs))
        .route("/v1/server_types", get(types))
        .route("/v1/pricing", get(pricing))
        .route("/v1/servers", get(list_servers).post(create_server))
        .route(
            "/v1/servers/{id}",
            get(get_server).put(update_server).delete(delete_server),
        )
        .route("/v1/servers/{id}/actions/{action}", post(server_action))
        .route("/v1/actions/{id}", get(get_action))
        .route("/v1/volumes", get(list_volumes).post(create_volume))
        .route("/v1/volumes/{id}", get(get_volume).delete(delete_volume))
        .route("/v1/volumes/{id}/actions/{action}", post(volume_action))
        .route("/v1/images", get(list_images))
        .route("/v1/images/{id}", get(get_image).delete(delete_image))
        .route("/v1/firewalls", get(list_firewalls).post(create_firewall))
        .route("/v1/firewalls/{id}/actions/{action}", post(firewall_action))
        .route("/v1/ssh_keys", get(list_ssh_keys).post(create_ssh_key))
        .route("/v1/placement_groups", get(list_pgs).post(create_pg))
        .route("/v1/placement_groups/{id}", get(get_pg).delete(delete_pg))
        .layer(middleware::from_fn_with_state(mock.clone(), gate))
        .with_state(mock)
}

/// Auth, request log and injected faults.
async fn gate(State(mock): State<Mock>, request: Request, next: Next) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    lock(&mock.state)
        .requests
        .push((method.clone(), path.clone()));
    let auth = request
        .headers()
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let any =
        mock.config.accept_any_token && auth.len() > "Bearer ".len() && auth.starts_with("Bearer ");
    if !any && auth != format!("Bearer {}", mock.config.token) {
        return error(401, "unauthorized", "unable to authenticate");
    }
    if let Some(f) = take_fault(&mock.faults, &method, &path) {
        let mut response = error(f.status, &f.code, &f.message);
        if let Some(s) = f.retry_after {
            let reset =
                time::OffsetDateTime::now_utc().unix_timestamp() + i64::try_from(s).unwrap_or(1);
            if let Ok(v) = HeaderValue::from_str(&reset.to_string()) {
                response.headers_mut().insert("RateLimit-Reset", v);
            }
        }
        return response;
    }
    next.run(request).await
}

type Q = Query<BTreeMap<String, String>>;

async fn locations() -> Response {
    let locs: Vec<Value> = datacenters()
        .as_array()
        .map(|a| a.iter().map(|d| d["location"].clone()).collect())
        .unwrap_or_default();
    ok(StatusCode::OK, json!({ "locations": locs }))
}

async fn dcs() -> Response {
    ok(StatusCode::OK, json!({ "datacenters": datacenters() }))
}

async fn types() -> Response {
    ok(StatusCode::OK, json!({ "server_types": server_types() }))
}

async fn pricing() -> Response {
    let ipv4: Vec<Value> = ["fsn1", "nbg1", "hel1", "ash", "hil"]
        .iter()
        .map(|l| json!({ "location": l, "price_hourly": { "net": "0.0008", "gross": "0.0010" }, "price_monthly": { "net": "0.5000", "gross": "0.5950" } }))
        .collect();
    let types: Vec<Value> = server_types()
        .as_array()
        .map(|a| {
            a.iter()
                .map(|t| json!({ "id": t["id"], "name": t["name"], "prices": t["prices"] }))
                .collect()
        })
        .unwrap_or_default();
    ok(
        StatusCode::OK,
        json!({ "pricing": { "currency": "EUR", "vat_rate": "19.00",
        "volume": { "price_per_gb_month": { "net": "0.0440", "gross": "0.0524" } },
        "primary_ips": [ { "type": "ipv4", "prices": ipv4 } ],
        "server_types": types } }),
    )
}

fn location_of_type(location: &str, server_type: u64) -> Option<bool> {
    let dcs = datacenters();
    let dc = dcs
        .as_array()?
        .iter()
        .find(|d| d["location"]["name"] == location)?;
    Some(
        dc["server_types"]["available"]
            .as_array()?
            .iter()
            .any(|t| t.as_u64() == Some(server_type)),
    )
}

fn parse_body(body: &Bytes) -> Result<Value, Response> {
    serde_json::from_slice(body).map_err(|_| error(400, "json_error", "invalid JSON"))
}

async fn list_servers(State(mock): State<Mock>, Query(q): Q) -> Response {
    let st = lock(&mock.state);
    let items: Vec<Value> = filtered(&st.servers, &q)
        .iter()
        .filter(|s| !s["id"].as_u64().is_some_and(|id| st.unlisted.contains(&id)))
        .map(|s| Mock::render_server(&st, s))
        .collect();
    ok(StatusCode::OK, page(items, "servers", &q))
}

async fn get_server(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    let st = lock(&mock.state);
    match st.servers.get(&id) {
        Some(s) => ok(
            StatusCode::OK,
            json!({ "server": Mock::render_server(&st, s) }),
        ),
        None => error(404, "not_found", "server not found"),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one POST /servers, every check in order"
)]
async fn create_server(State(mock): State<Mock>, body: Bytes) -> Response {
    let b = match parse_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut st = lock(&mock.state);
    let Some(name) = b["name"].as_str() else {
        return error(400, "invalid_input", "name is required");
    };
    if st.servers.values().any(|s| s["name"] == name) {
        return error(409, "uniqueness_error", "server name is already used");
    }
    if st.servers.len() >= mock.config.server_limit {
        return error(403, "resource_limit_exceeded", "server limit reached");
    }
    let Some(ty) = server_types()
        .as_array()
        .and_then(|a| a.iter().find(|t| t["name"] == b["server_type"]).cloned())
    else {
        return error(400, "invalid_input", "unknown server_type");
    };
    let location = b["location"].as_str().unwrap_or("fsn1").to_owned();
    match location_of_type(&location, ty["id"].as_u64().unwrap_or_default()) {
        None => return error(400, "invalid_input", "unknown location"),
        Some(false) => {
            return error(
                412,
                "resource_unavailable",
                "server type unavailable in location",
            );
        }
        Some(true) => {}
    }
    let image_id = b["image"]
        .as_u64()
        .or_else(|| b["image"].as_str().and_then(|s| s.parse().ok()));
    let image = image_id.and_then(|i| st.images.get(&i).cloned());
    if image.is_none() && b["image"].as_str().is_none_or(|s| !s.starts_with("ubuntu")) {
        return error(400, "invalid_input", "image not found");
    }
    let volume_ids: Vec<u64> = b["volumes"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    for v in &volume_ids {
        match st.volumes.get(v) {
            None => return error(404, "not_found", "volume not found"),
            Some(vol) if !vol["server"].is_null() => {
                return error(409, "conflict", "volume is attached");
            }
            Some(vol) if vol["location"]["name"] != location => {
                return error(400, "invalid_input", "volume is in another location");
            }
            Some(_) => {}
        }
    }
    let pg = b["placement_group"].as_u64();
    if let Some(pg) = pg {
        let Some(g) = st.placement_groups.get(&pg) else {
            return error(404, "not_found", "placement group not found");
        };
        if g["servers"].as_array().map_or(0, Vec::len) >= 10 {
            return error(412, "placement_error", "placement group is full");
        }
    }
    let id = st.id();
    let ip_tail = id % 250 + 2;
    let server = json!({
        "id": id, "name": name, "status": "initializing", "created": now_rfc3339(),
        "labels": b.get("labels").cloned().unwrap_or(json!({})),
        "server_type": { "id": ty["id"], "name": ty["name"], "cores": ty["cores"], "memory": ty["memory"], "disk": ty["disk"] },
        "image": image.unwrap_or(json!({ "id": 1, "name": b["image"], "type": "system" })),
        "datacenter": { "name": format!("{location}-dc1"), "location": { "name": location } },
        "public_net": {
            "ipv4": if b["public_net"]["enable_ipv4"] == false { Value::Null } else { json!({ "ip": format!("203.0.113.{ip_tail}") }) },
            "ipv6": if b["public_net"]["enable_ipv6"] == false { Value::Null } else { json!({ "ip": format!("2001:db8:{id:x}::/64") }) },
            "firewalls": [] },
        "volumes": volume_ids,
        "protection": { "delete": false, "rebuild": false },
        "placement_group": pg.map_or(Value::Null, |p| json!({ "id": p })),
        "ssh_keys": b.get("ssh_keys").cloned().unwrap_or(json!([])),
        "user_data": b.get("user_data").cloned().unwrap_or(Value::Null),
    });
    st.servers.insert(id, server);
    for v in &volume_ids {
        if let Some(vol) = st.volumes.get_mut(v) {
            vol["server"] = json!(id);
        }
    }
    if let Some(pg) = pg
        && let Some(list) = st
            .placement_groups
            .get_mut(&pg)
            .and_then(|g| g["servers"].as_array_mut())
    {
        list.push(json!(id));
    }
    // Firewalls named directly in the request.
    if let Some(fws) = b["firewalls"].as_array() {
        for f in fws {
            if let Some(fid) = f["firewall"].as_u64()
                && let Some(fw) = st.firewalls.get_mut(&fid)
                && let Some(list) = fw["applied_to"].as_array_mut()
            {
                list.push(json!({ "type": "server", "server": { "id": id } }));
            }
        }
    }
    let start = b["start_after_create"] != false;
    let action = mock.action(
        &mut st,
        "create_server",
        json!([{ "id": id, "type": "server" }]),
        Effect::ServerStatus(id, if start { "running" } else { "off" }),
    );
    let rendered = Mock::render_server(&st, &st.servers[&id]);
    ok(
        StatusCode::CREATED,
        json!({ "server": rendered, "action": action, "next_actions": [], "root_password": Value::Null }),
    )
}

async fn update_server(State(mock): State<Mock>, Path(id): Path<u64>, body: Bytes) -> Response {
    let b = match parse_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut st = lock(&mock.state);
    let Some(s) = st.servers.get_mut(&id) else {
        return error(404, "not_found", "server not found");
    };
    if let Some(labels) = b.get("labels") {
        s["labels"] = labels.clone();
    }
    if let Some(name) = b.get("name") {
        s["name"] = name.clone();
    }
    let s = s.clone();
    ok(
        StatusCode::OK,
        json!({ "server": Mock::render_server(&st, &s) }),
    )
}

async fn delete_server(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    let mut st = lock(&mock.state);
    let Some(s) = st.servers.get(&id) else {
        return error(404, "not_found", "server not found");
    };
    if s["protection"]["delete"] == true {
        return error(403, "protected", "server is delete-protected");
    }
    let action = mock.action(
        &mut st,
        "delete_server",
        json!([{ "id": id, "type": "server" }]),
        Effect::RemoveServer(id),
    );
    ok(StatusCode::OK, json!({ "action": action }))
}

async fn server_action(
    State(mock): State<Mock>,
    Path((id, action)): Path<(u64, String)>,
    body: Bytes,
) -> Response {
    let b = if body.is_empty() {
        json!({})
    } else {
        match parse_body(&body) {
            Ok(b) => b,
            Err(r) => return r,
        }
    };
    let mut st = lock(&mock.state);
    let Some(server) = st.servers.get(&id).cloned() else {
        return error(404, "not_found", "server not found");
    };
    let res = json!([{ "id": id, "type": "server" }]);
    let action = match action.as_str() {
        "poweron" => mock.action(
            &mut st,
            "start_server",
            res,
            Effect::ServerStatus(id, "running"),
        ),
        "shutdown" => mock.action(
            &mut st,
            "shutdown_server",
            res,
            Effect::ServerStatus(id, "off"),
        ),
        "poweroff" => mock.action(&mut st, "stop_server", res, Effect::ServerStatus(id, "off")),
        "change_protection" => {
            if let Some(s) = st.servers.get_mut(&id) {
                if let Some(d) = b["delete"].as_bool() {
                    s["protection"]["delete"] = json!(d);
                }
                if let Some(r) = b["rebuild"].as_bool() {
                    s["protection"]["rebuild"] = json!(r);
                }
            }
            mock.action(&mut st, "change_protection", res, Effect::None)
        }
        "change_type" => {
            if server["status"] != "off" {
                return error(412, "server_not_stopped", "server must be stopped");
            }
            let Some(ty) = server_types()
                .as_array()
                .and_then(|a| a.iter().find(|t| t["name"] == b["server_type"]).cloned())
            else {
                return error(400, "invalid_input", "unknown server_type");
            };
            if let Some(s) = st.servers.get_mut(&id) {
                s["server_type"] = json!({ "id": ty["id"], "name": ty["name"], "cores": ty["cores"], "memory": ty["memory"], "disk": ty["disk"] });
            }
            mock.action(&mut st, "change_server_type", res, Effect::None)
        }
        "create_image" => {
            let image_id = st.id();
            st.images.insert(image_id, json!({ "id": image_id, "type": b["type"].as_str().unwrap_or("snapshot"),
                "status": "creating", "description": b["description"], "created": now_rfc3339(),
                "labels": b.get("labels").cloned().unwrap_or(json!({})), "created_from": { "id": id } }));
            let action = mock.action(
                &mut st,
                "create_image",
                json!([{ "id": id, "type": "server" }, { "id": image_id, "type": "image" }]),
                Effect::ImageAvailable(image_id),
            );
            let image = st.images[&image_id].clone();
            return ok(
                StatusCode::CREATED,
                json!({ "image": image, "action": action }),
            );
        }
        _ => return error(400, "invalid_input", "unknown action"),
    };
    ok(StatusCode::CREATED, json!({ "action": action }))
}

async fn get_action(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    let mut st = lock(&mock.state);
    let Some(row) = st.actions.get_mut(&id) else {
        return error(404, "not_found", "action not found");
    };
    let mut effect = None;
    if row.polls_left > 0 {
        row.polls_left -= 1;
        if row.polls_left == 0 {
            row.body["status"] = json!("success");
            row.body["progress"] = json!(100);
            row.body["finished"] = json!(now_rfc3339());
            effect = Some(row.effect.clone());
        }
    }
    let body = row.body.clone();
    if let Some(e) = effect {
        apply(&mut st, &e);
    }
    ok(StatusCode::OK, json!({ "action": body }))
}

async fn list_volumes(State(mock): State<Mock>, Query(q): Q) -> Response {
    let st = lock(&mock.state);
    ok(
        StatusCode::OK,
        page(filtered(&st.volumes, &q), "volumes", &q),
    )
}

async fn get_volume(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    match lock(&mock.state).volumes.get(&id) {
        Some(v) => ok(StatusCode::OK, json!({ "volume": v })),
        None => error(404, "not_found", "volume not found"),
    }
}

async fn create_volume(State(mock): State<Mock>, body: Bytes) -> Response {
    let b = match parse_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut st = lock(&mock.state);
    let Some(name) = b["name"].as_str() else {
        return error(400, "invalid_input", "name is required");
    };
    if st.volumes.values().any(|v| v["name"] == name) {
        return error(409, "uniqueness_error", "volume name is already used");
    }
    let size = b["size"].as_u64().unwrap_or(0);
    if !(10..=10240).contains(&size) {
        return error(400, "invalid_input", "size must be 10-10240 GB");
    }
    let location = b["location"].as_str().unwrap_or("fsn1");
    let id = st.id();
    st.volumes.insert(id, json!({ "id": id, "name": name, "size": size, "server": b.get("server").cloned().unwrap_or(Value::Null),
        "location": { "name": location }, "labels": b.get("labels").cloned().unwrap_or(json!({})),
        "protection": { "delete": false }, "status": "available", "format": b.get("format").cloned().unwrap_or(Value::Null),
        "linux_device": format!("/dev/disk/by-id/scsi-0HC_Volume_{id}"), "created": now_rfc3339() }));
    let action = mock.action(
        &mut st,
        "create_volume",
        json!([{ "id": id, "type": "volume" }]),
        Effect::None,
    );
    let v = st.volumes[&id].clone();
    ok(
        StatusCode::CREATED,
        json!({ "volume": v, "action": action, "next_actions": [] }),
    )
}

async fn volume_action(
    State(mock): State<Mock>,
    Path((id, action)): Path<(u64, String)>,
    body: Bytes,
) -> Response {
    let b = if body.is_empty() {
        json!({})
    } else {
        match parse_body(&body) {
            Ok(b) => b,
            Err(r) => return r,
        }
    };
    let mut st = lock(&mock.state);
    let Some(volume) = st.volumes.get(&id).cloned() else {
        return error(404, "not_found", "volume not found");
    };
    let res = json!([{ "id": id, "type": "volume" }]);
    match action.as_str() {
        "attach" => {
            let Some(server) = b["server"].as_u64() else {
                return error(400, "invalid_input", "server is required");
            };
            if !volume["server"].is_null() && volume["server"].as_u64() != Some(server) {
                return error(409, "conflict", "volume is attached to another server");
            }
            if let Some(v) = st.volumes.get_mut(&id) {
                v["server"] = json!(server);
            }
            if let Some(s) = st.servers.get_mut(&server)
                && let Some(list) = s["volumes"].as_array_mut()
                && !list.iter().any(|v| v.as_u64() == Some(id))
            {
                list.push(json!(id));
            }
        }
        "detach" => {
            if let Some(server) = volume["server"].as_u64()
                && let Some(list) = st
                    .servers
                    .get_mut(&server)
                    .and_then(|s| s["volumes"].as_array_mut())
            {
                list.retain(|v| v.as_u64() != Some(id));
            }
            if let Some(v) = st.volumes.get_mut(&id) {
                v["server"] = Value::Null;
            }
        }
        "resize" => {
            let size = b["size"].as_u64().unwrap_or(0);
            if size < volume["size"].as_u64().unwrap_or(0) {
                return error(400, "invalid_input", "volumes can only grow");
            }
            if let Some(v) = st.volumes.get_mut(&id) {
                v["size"] = json!(size);
            }
        }
        "change_protection" => {
            if let Some(d) = b["delete"].as_bool()
                && let Some(v) = st.volumes.get_mut(&id)
            {
                v["protection"]["delete"] = json!(d);
            }
        }
        _ => return error(400, "invalid_input", "unknown action"),
    }
    let a = mock.action(&mut st, &format!("{action}_volume"), res, Effect::None);
    ok(StatusCode::CREATED, json!({ "action": a }))
}

async fn delete_volume(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    let mut st = lock(&mock.state);
    let Some(v) = st.volumes.get(&id) else {
        return error(404, "not_found", "volume not found");
    };
    if v["protection"]["delete"] == true {
        return error(403, "protected", "volume is delete-protected");
    }
    if !v["server"].is_null() {
        return error(409, "conflict", "volume is attached");
    }
    st.volumes.remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

async fn list_images(State(mock): State<Mock>, Query(q): Q) -> Response {
    let st = lock(&mock.state);
    let items: Vec<Value> = filtered(&st.images, &q)
        .into_iter()
        .filter(|i| q.get("type").is_none_or(|t| i["type"] == t.as_str()))
        .filter(|i| q.get("status").is_none_or(|s| i["status"] == s.as_str()))
        .collect();
    ok(StatusCode::OK, page(items, "images", &q))
}

async fn get_image(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    match lock(&mock.state).images.get(&id) {
        Some(i) => ok(StatusCode::OK, json!({ "image": i })),
        None => error(404, "not_found", "image not found"),
    }
}

async fn delete_image(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    if lock(&mock.state).images.remove(&id).is_some() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        error(404, "not_found", "image not found")
    }
}

async fn list_firewalls(State(mock): State<Mock>, Query(q): Q) -> Response {
    let st = lock(&mock.state);
    ok(
        StatusCode::OK,
        page(filtered(&st.firewalls, &q), "firewalls", &q),
    )
}

async fn create_firewall(State(mock): State<Mock>, body: Bytes) -> Response {
    let b = match parse_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut st = lock(&mock.state);
    let Some(name) = b["name"].as_str() else {
        return error(400, "invalid_input", "name is required");
    };
    if st.firewalls.values().any(|f| f["name"] == name) {
        return error(409, "uniqueness_error", "firewall name is already used");
    }
    let id = st.id();
    st.firewalls.insert(id, json!({ "id": id, "name": name, "labels": b.get("labels").cloned().unwrap_or(json!({})),
        "rules": b.get("rules").cloned().unwrap_or(json!([])), "applied_to": b.get("apply_to").cloned().unwrap_or(json!([])),
        "created": now_rfc3339() }));
    let fw = st.firewalls[&id].clone();
    ok(
        StatusCode::CREATED,
        json!({ "firewall": fw, "actions": [] }),
    )
}

async fn firewall_action(
    State(mock): State<Mock>,
    Path((id, action)): Path<(u64, String)>,
    body: Bytes,
) -> Response {
    let b = match parse_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut st = lock(&mock.state);
    let Some(fw) = st.firewalls.get_mut(&id) else {
        return error(404, "not_found", "firewall not found");
    };
    match action.as_str() {
        "set_rules" => fw["rules"] = b.get("rules").cloned().unwrap_or(json!([])),
        "apply_to_resources" => {
            if let (Some(list), Some(add)) =
                (fw["applied_to"].as_array_mut(), b["apply_to"].as_array())
            {
                for a in add {
                    if !list.contains(a) {
                        list.push(a.clone());
                    }
                }
            }
        }
        "remove_from_resources" => {
            if let (Some(list), Some(rm)) =
                (fw["applied_to"].as_array_mut(), b["remove_from"].as_array())
            {
                list.retain(|a| !rm.contains(a));
            }
        }
        _ => return error(400, "invalid_input", "unknown action"),
    }
    let a = mock.action(
        &mut st,
        &action,
        json!([{ "id": id, "type": "firewall" }]),
        Effect::None,
    );
    ok(StatusCode::CREATED, json!({ "actions": [a] }))
}

async fn list_ssh_keys(State(mock): State<Mock>, Query(q): Q) -> Response {
    let st = lock(&mock.state);
    ok(
        StatusCode::OK,
        page(filtered(&st.ssh_keys, &q), "ssh_keys", &q),
    )
}

async fn create_ssh_key(State(mock): State<Mock>, body: Bytes) -> Response {
    let b = match parse_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut st = lock(&mock.state);
    let (Some(name), Some(public_key)) = (b["name"].as_str(), b["public_key"].as_str()) else {
        return error(400, "invalid_input", "name and public_key are required");
    };
    if !public_key.starts_with("ssh-ed25519 ") {
        return error(400, "invalid_input", "invalid public key");
    }
    if st.ssh_keys.values().any(|k| k["name"] == name) {
        return error(409, "uniqueness_error", "SSH key name is already used");
    }
    let id = st.id();
    st.ssh_keys.insert(
        id,
        json!({ "id": id, "name": name, "public_key": public_key, "fingerprint": "mock",
        "labels": b.get("labels").cloned().unwrap_or(json!({})), "created": now_rfc3339() }),
    );
    let k = st.ssh_keys[&id].clone();
    ok(StatusCode::CREATED, json!({ "ssh_key": k }))
}

async fn list_pgs(State(mock): State<Mock>, Query(q): Q) -> Response {
    let st = lock(&mock.state);
    ok(
        StatusCode::OK,
        page(filtered(&st.placement_groups, &q), "placement_groups", &q),
    )
}

async fn get_pg(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    match lock(&mock.state).placement_groups.get(&id) {
        Some(g) => ok(StatusCode::OK, json!({ "placement_group": g })),
        None => error(404, "not_found", "placement group not found"),
    }
}

async fn create_pg(State(mock): State<Mock>, body: Bytes) -> Response {
    let b = match parse_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut st = lock(&mock.state);
    let Some(name) = b["name"].as_str() else {
        return error(400, "invalid_input", "name is required");
    };
    if st.placement_groups.values().any(|g| g["name"] == name) {
        return error(
            409,
            "uniqueness_error",
            "placement group name is already used",
        );
    }
    let id = st.id();
    st.placement_groups.insert(id, json!({ "id": id, "name": name, "type": b["type"].as_str().unwrap_or("spread"),
        "servers": [], "labels": b.get("labels").cloned().unwrap_or(json!({})), "created": now_rfc3339() }));
    let g = st.placement_groups[&id].clone();
    ok(StatusCode::CREATED, json!({ "placement_group": g }))
}

async fn delete_pg(State(mock): State<Mock>, Path(id): Path<u64>) -> Response {
    if lock(&mock.state).placement_groups.remove(&id).is_some() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        error(404, "not_found", "placement group not found")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{HcloudConfig, HcloudMock};
    use crate::Fault;

    async fn call(
        mock: &HcloudMock,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let client = reqwest::Client::new();
        let mut req = client
            .request(method, format!("{}{path}", mock.base_url))
            .bearer_auth(mock.token());
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn a_server_is_created_runs_after_its_action_and_is_deleted() {
        let mock = HcloudMock::spawn(HcloudConfig::default()).await.unwrap();
        let (s, b) = call(&mock, reqwest::Method::POST, "/servers", Some(json!({ "name": "ag-1", "server_type": "cpx31",
            "image": "ubuntu-26.04", "location": "fsn1", "labels": { "one.ever.co/role": "agent-instance" } }))).await;
        assert_eq!(s, 201, "{b}");
        let id = b["server"]["id"].as_u64().unwrap();
        assert_eq!(b["server"]["status"], "initializing");
        let action = b["action"]["id"].as_u64().unwrap();
        let (_, a) = call(
            &mock,
            reqwest::Method::GET,
            &format!("/actions/{action}"),
            None,
        )
        .await;
        assert_eq!(a["action"]["status"], "success");
        let (_, srv) = call(&mock, reqwest::Method::GET, &format!("/servers/{id}"), None).await;
        assert_eq!(srv["server"]["status"], "running");
        assert!(
            srv["server"].get("user_data").is_none(),
            "GET never returns user_data"
        );
        let (s, _) = call(
            &mock,
            reqwest::Method::POST,
            "/servers",
            Some(json!({ "name": "ag-1", "server_type": "cpx31", "image": "ubuntu-26.04" })),
        )
        .await;
        assert_eq!(s, 409, "names are unique");
        let (s, _) = call(
            &mock,
            reqwest::Method::GET,
            "/servers?label_selector=one.ever.co/role=agent-instance",
            None,
        )
        .await;
        assert_eq!(s, 200);
        let (_, d) = call(
            &mock,
            reqwest::Method::DELETE,
            &format!("/servers/{id}"),
            None,
        )
        .await;
        let action = d["action"]["id"].as_u64().unwrap();
        call(
            &mock,
            reqwest::Method::GET,
            &format!("/actions/{action}"),
            None,
        )
        .await;
        let (s, _) = call(&mock, reqwest::Method::GET, &format!("/servers/{id}"), None).await;
        assert_eq!(s, 404);
    }

    #[tokio::test]
    async fn faults_answer_first_and_tokens_are_checked() {
        let mock = HcloudMock::spawn(HcloudConfig::default()).await.unwrap();
        mock.inject(Fault::on("/locations", 429, "rate_limit_exceeded", 1).retry_after(1));
        let (s, b) = call(&mock, reqwest::Method::GET, "/locations", None).await;
        assert_eq!(
            (s, b["error"]["code"].as_str()),
            (429, Some("rate_limit_exceeded"))
        );
        let (s, _) = call(&mock, reqwest::Method::GET, "/locations", None).await;
        assert_eq!(s, 200, "the fault answered once");
        let r = reqwest::get(format!("{}/locations", mock.base_url))
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401);
    }

    #[tokio::test]
    async fn label_selector_firewalls_apply_to_matching_servers() {
        let mock = HcloudMock::spawn(HcloudConfig::default()).await.unwrap();
        let (_, fw) = call(&mock, reqwest::Method::POST, "/firewalls", Some(json!({ "name": "fw", "apply_to": [
            { "type": "label_selector", "label_selector": { "selector": "role=agent,net!=denyall" } } ] }))).await;
        let fid = fw["firewall"]["id"].clone();
        let (_, b) = call(
            &mock,
            reqwest::Method::POST,
            "/servers",
            Some(json!({ "name": "ag-2", "server_type": "cx22",
            "image": "ubuntu-26.04", "labels": { "role": "agent" } })),
        )
        .await;
        let id = b["server"]["id"].as_u64().unwrap();
        assert_eq!(b["server"]["public_net"]["firewalls"][0]["id"], fid);
        call(
            &mock,
            reqwest::Method::PUT,
            &format!("/servers/{id}"),
            Some(json!({ "labels": { "role": "agent", "net": "denyall" } })),
        )
        .await;
        let (_, srv) = call(&mock, reqwest::Method::GET, &format!("/servers/{id}"), None).await;
        assert_eq!(srv["server"]["public_net"]["firewalls"], json!([]));
    }
}
