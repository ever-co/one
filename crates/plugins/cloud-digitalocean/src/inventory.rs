//! What a connected DigitalOcean account holds (spec 081): the `inventory` capability of the
//! `cloud` contract, read-only.
//!
//! Every request is a `GET` through the plugin's outbound client (its manifest's host and the
//! configured endpoint only), with a 15-second timeout and a body read through
//! [`ever_one_outbound::json_capped`]. Lists page with `page` and `per_page`; the next page is the
//! `page` number read from `links.pages.next`, so the plugin never follows an address an answer
//! names. A 429 is [`CloudError::RateLimited`] with its `Retry-After`.
//!
//! Each object is built from the fields this module names and nothing else: a managed database's
//! `connection`, `private_connection`, `users` and every other credential-bearing field of the
//! answer are never read into an object.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_account_api::kinds;
use ever_one_cloud_api::Credentials;
use ever_one_cloud_api::inventory::{
    CloudAccountInfo, CloudError, CloudInventory, CloudLink, CloudObject, InventoryBudget,
    InventoryPage,
};
use serde_json::{Number, Value, json};

use crate::DigitalOcean;

mod snapshots;

/// The kinds the account lists (object storage is not on this API).
pub const KINDS: &[&str] = &[
    kinds::SERVER,
    kinds::VOLUME,
    kinds::ADDRESS,
    kinds::FIREWALL,
    kinds::BALANCER,
    kinds::DATABASE,
    kinds::CLUSTER,
    kinds::ZONE,
];

/// The provider's API limit: 5,000 requests an hour, 250 a minute.
pub const BUDGET: InventoryBudget = InventoryBudget {
    per_hour: 5_000,
    burst: 250,
};

/// One request's time.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// The largest error body read for its message.
const ERROR_BODY_CAP: usize = 64 * 1024;
/// The highest page number asked for.
const MAX_PAGE: u32 = 100_000;
/// The page size of zones, at most: each domain of a listing carries its whole zone file, so a
/// page of 100 large zones passed the body cap and failed the kind on every scan. Ten zones a
/// page leave each about 800 KiB of the 8 MiB cap (some ten thousand records); one zone larger
/// than the whole cap still fails the kind.
const ZONE_PER_PAGE: u32 = 10;

/// Where a kind is listed and described, and the keys its answers carry the objects under.
struct Endpoint {
    list: &'static str,
    many: &'static str,
    one: &'static str,
}

fn endpoint(kind: &str) -> Option<Endpoint> {
    let (list, many, one) = match kind {
        kinds::SERVER => ("/v2/droplets", "droplets", "droplet"),
        kinds::SNAPSHOT => ("/v2/snapshots", "snapshots", "snapshot"),
        kinds::VOLUME => ("/v2/volumes", "volumes", "volume"),
        kinds::ADDRESS => ("/v2/reserved_ips", "reserved_ips", "reserved_ip"),
        kinds::FIREWALL => ("/v2/firewalls", "firewalls", "firewall"),
        kinds::BALANCER => ("/v2/load_balancers", "load_balancers", "load_balancer"),
        kinds::DATABASE => ("/v2/databases", "databases", "database"),
        kinds::CLUSTER => (
            "/v2/kubernetes/clusters",
            "kubernetes_clusters",
            "kubernetes_cluster",
        ),
        kinds::ZONE => ("/v2/domains", "domains", "domain"),
        _ => return None,
    };
    Some(Endpoint { list, many, one })
}

/// Whether `id` may go into a request path: letters, digits and `-._:`, 1 to 200 of them.
fn path_safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':'))
        && !id.contains("..")
}

/// The `Retry-After` of an answer, in seconds.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// An answer's `message`, cut short.
fn message_of(body: &Value) -> String {
    body.get("message")
        .and_then(Value::as_str)
        .unwrap_or("request failed")
        .chars()
        .take(200)
        .collect()
}

impl DigitalOcean {
    /// One `GET` of `path_and_query`, its JSON answer, or the typed error.
    async fn read(
        &self,
        credentials: &Credentials,
        path_and_query: &str,
    ) -> Result<Value, CloudError> {
        let token = self
            .token(credentials)
            .map_err(|_| CloudError::Unauthorized("no DigitalOcean token".into()))?;
        let response = self
            .http
            .get(format!("{}{path_and_query}", self.base))
            .bearer_auth(token)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| CloudError::Transient(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        if status == 200 {
            return ever_one_outbound::json_capped(response, ever_one_outbound::DEFAULT_BODY_CAP)
                .await
                .map_err(|e| match e {
                    ever_one_outbound::BodyError::Read(why) => CloudError::Transient(why),
                    other => CloudError::Invalid(other.to_string()),
                });
        }
        let wait = retry_after(response.headers());
        let body: Value = ever_one_outbound::json_capped(response, ERROR_BODY_CAP)
            .await
            .unwrap_or(Value::Null);
        Err(match status {
            401 => CloudError::Unauthorized(message_of(&body)),
            403 => CloudError::Forbidden(message_of(&body)),
            404 => CloudError::NotFound,
            429 => CloudError::RateLimited { retry_after: wait },
            500..=599 => CloudError::Transient(format!("{status}: {}", message_of(&body))),
            _ => CloudError::Invalid(format!("{status}: {}", message_of(&body))),
        })
    }
}

/// The next page's number, read from `links.pages.next` (an address the plugin never follows).
/// None when the answer names no next page (`links`, `pages` or `next` absent, or `next` is
/// `null`). A `next` that names no usable page (not an address, no `page`, not a page after
/// `current`, past the highest) is `Invalid`: paging must never stop silently, which would read
/// as the rest of the kind being gone.
fn next_page(body: &Value, current: u32) -> Result<Option<String>, CloudError> {
    let next = match body.pointer("/links/pages/next") {
        None | Some(Value::Null) => return Ok(None),
        Some(next) => next,
    };
    let unusable =
        || CloudError::Invalid("the answer's next page has no usable page number".into());
    let url = next
        .as_str()
        .and_then(|next| url::Url::parse(next).ok())
        .ok_or_else(unusable)?;
    url.query_pairs()
        .find(|(k, _)| k == "page")
        .and_then(|(_, v)| v.parse::<u32>().ok())
        .filter(|p| *p > current && *p <= MAX_PAGE)
        .map(|p| Some(p.to_string()))
        .ok_or_else(unusable)
}

/// The objects of a listing answer of `kind`, under its key `many`. An explicit `null` there is
/// an empty list. An answer that is not an object, has no such key or holds anything else there
/// is `Invalid` (a maintenance page, a changed API): the kind fails and keeps its earlier items,
/// where an empty list would have aged every one of them out.
fn listed(kind: &str, many: &str, body: &Value) -> Result<Vec<CloudObject>, CloudError> {
    let Some(answer) = body.as_object() else {
        return Err(CloudError::Invalid(format!(
            "the `{many}` answer is not an object"
        )));
    };
    match answer.get(many) {
        Some(Value::Array(all)) => Ok(all.iter().filter_map(|o| object_of(kind, o)).collect()),
        Some(Value::Null) => Ok(Vec::new()),
        Some(_) => Err(CloudError::Invalid(format!(
            "`{many}` of the answer is not a list"
        ))),
        None => Err(CloudError::Invalid(format!("the answer has no `{many}`"))),
    }
}

fn text(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
}

fn id_of(value: &Value, field: &str) -> Option<String> {
    text(value, &format!("/{field}"))
}

/// A list of numbers or texts as the ids they are.
fn ids(value: &Value, pointer: &str) -> Vec<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_array)
        .map(|all| {
            all.iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn tags(value: &Value) -> Vec<String> {
    value
        .get("tags")
        .and_then(Value::as_array)
        .map(|all| {
            all.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Dollars as cents, read from the number's own digits (money never goes through a float).
fn cents(number: &Number) -> Option<i64> {
    let text = number.to_string();
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let whole: i64 = whole.parse().ok()?;
    let mut digits: String = fraction.chars().take(2).collect();
    while digits.len() < 2 {
        digits.push('0');
    }
    let fraction: i64 = digits.parse().ok()?;
    whole.checked_mul(100)?.checked_add(fraction)
}

fn state_of(status: Option<&str>) -> &'static str {
    match status {
        Some("active" | "online" | "running") => "running",
        Some("off" | "archive" | "stopped") => "stopped",
        Some("errored" | "error" | "degraded") => "failed",
        _ => "unknown",
    }
}

fn link(rel: &str, kind: &str, native_id: String) -> CloudLink {
    CloudLink {
        rel: rel.to_owned(),
        kind: kind.to_owned(),
        native_id,
    }
}

/// Puts the non-null facts into a map.
fn facts(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> BTreeMap<String, Value> {
    pairs
        .into_iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

fn opt(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::String)
}

/// The public, private and v6 addresses of a droplet.
fn addresses(droplet: &Value) -> (Option<String>, Option<String>, Option<String>) {
    let of = |family: &str, kind: &str| {
        droplet
            .pointer(&format!("/networks/{family}"))
            .and_then(Value::as_array)
            .and_then(|all| {
                all.iter()
                    .find(|a| a.get("type").and_then(Value::as_str) == Some(kind))
                    .and_then(|a| a.get("ip_address").and_then(Value::as_str))
            })
            .map(str::to_owned)
    };
    (of("v4", "public"), of("v4", "private"), of("v6", "public"))
}

fn server(d: &Value) -> Option<CloudObject> {
    let native_id = id_of(d, "id")?;
    let (ipv4, private_ipv4, ipv6) = addresses(d);
    let monthly = d
        .pointer("/size/price_monthly")
        .and_then(Value::as_number)
        .and_then(cents);
    let image = text(d, "/image/slug").or_else(|| {
        match (text(d, "/image/distribution"), text(d, "/image/name")) {
            (Some(dist), Some(name)) => Some(format!("{dist} {name}")),
            (one, other) => one.or(other),
        }
    });
    Some(CloudObject {
        kind: kinds::SERVER.to_owned(),
        name: text(d, "/name").unwrap_or_else(|| native_id.clone()),
        state: state_of(d.get("status").and_then(Value::as_str)).to_owned(),
        facts: facts([
            ("region", opt(text(d, "/region/slug"))),
            ("size", opt(text(d, "/size_slug"))),
            ("vcpus", d.get("vcpus").cloned().unwrap_or(Value::Null)),
            (
                "memory_mib",
                d.get("memory").cloned().unwrap_or(Value::Null),
            ),
            ("disk_gb", d.get("disk").cloned().unwrap_or(Value::Null)),
            ("image", opt(image)),
            ("ipv4", opt(ipv4)),
            ("ipv6", opt(ipv6)),
            ("private_ipv4", opt(private_ipv4)),
            ("status", opt(text(d, "/status"))),
            ("created_at", opt(text(d, "/created_at"))),
            ("monthly_estimate", monthly.map_or(Value::Null, Value::from)),
            (
                "estimate_basis",
                monthly.map_or(Value::Null, |_| json!("provider_list")),
            ),
        ]),
        links: ids(d, "/volume_ids")
            .into_iter()
            .map(|v| link("mounts", kinds::VOLUME, v))
            .collect(),
        tags: tags(d),
        native_id,
    })
}

fn volume(v: &Value) -> Option<CloudObject> {
    let native_id = id_of(v, "id")?;
    Some(CloudObject {
        kind: kinds::VOLUME.to_owned(),
        name: text(v, "/name").unwrap_or_else(|| native_id.clone()),
        state: "unknown".to_owned(),
        facts: facts([
            ("region", opt(text(v, "/region/slug"))),
            (
                "size_gb",
                v.get("size_gigabytes").cloned().unwrap_or(Value::Null),
            ),
            ("filesystem", opt(text(v, "/filesystem_type"))),
            ("attached", Value::Bool(!ids(v, "/droplet_ids").is_empty())),
        ]),
        links: Vec::new(),
        tags: tags(v),
        native_id,
    })
}

fn address(a: &Value) -> Option<CloudObject> {
    let ip = text(a, "/ip")?;
    let droplet = text(a, "/droplet/id");
    Some(CloudObject {
        kind: kinds::ADDRESS.to_owned(),
        name: ip.clone(),
        state: "unknown".to_owned(),
        facts: facts([
            ("ip", Value::String(ip.clone())),
            (
                "family",
                json!(if ip.contains(':') { "ipv6" } else { "ipv4" }),
            ),
            ("region", opt(text(a, "/region/slug"))),
            ("assigned", Value::Bool(droplet.is_some())),
        ]),
        links: droplet
            .into_iter()
            .map(|d| link("routes_to", kinds::SERVER, d))
            .collect(),
        tags: Vec::new(),
        native_id: ip,
    })
}

/// The number of sources a firewall rule names.
fn sources(rule: &Value, field: &str) -> usize {
    rule.get(field).and_then(Value::as_object).map_or(0, |s| {
        s.values().filter_map(Value::as_array).map(Vec::len).sum()
    })
}

fn firewall(f: &Value) -> Option<CloudObject> {
    let native_id = id_of(f, "id")?;
    let inbound: Vec<Value> = f
        .get("inbound_rules")
        .and_then(Value::as_array)
        .map(|rules| {
            rules
                .iter()
                .map(|r| {
                    json!({
                        "port": text(r, "/ports"),
                        "protocol": text(r, "/protocol"),
                        "sources": sources(r, "sources"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let outbound = f
        .get("outbound_rules")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    Some(CloudObject {
        kind: kinds::FIREWALL.to_owned(),
        name: text(f, "/name").unwrap_or_else(|| native_id.clone()),
        state: state_of(f.get("status").and_then(Value::as_str)).to_owned(),
        facts: facts([
            ("inbound", Value::Array(inbound)),
            ("outbound_rules", json!(outbound)),
            ("applies_to_count", json!(ids(f, "/droplet_ids").len())),
        ]),
        links: Vec::new(),
        tags: tags(f),
        native_id,
    })
}

fn balancer(b: &Value) -> Option<CloudObject> {
    let native_id = id_of(b, "id")?;
    let forwarding: Vec<Value> = b
        .get("forwarding_rules")
        .and_then(Value::as_array)
        .map(|rules| {
            rules
                .iter()
                .map(|r| {
                    json!({
                        "entry": format!("{}:{}", text(r, "/entry_protocol").unwrap_or_default(),
                                         text(r, "/entry_port").unwrap_or_default()),
                        "target": format!("{}:{}", text(r, "/target_protocol").unwrap_or_default(),
                                          text(r, "/target_port").unwrap_or_default()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let targets = ids(b, "/droplet_ids");
    Some(CloudObject {
        kind: kinds::BALANCER.to_owned(),
        name: text(b, "/name").unwrap_or_else(|| native_id.clone()),
        state: state_of(b.get("status").and_then(Value::as_str)).to_owned(),
        facts: facts([
            ("region", opt(text(b, "/region/slug"))),
            ("ip", opt(text(b, "/ip"))),
            ("forwarding", Value::Array(forwarding)),
            ("health_path", opt(text(b, "/health_check/path"))),
            ("targets_count", json!(targets.len())),
        ]),
        links: targets
            .into_iter()
            .map(|d| link("routes_to", kinds::SERVER, d))
            .collect(),
        tags: tags(b),
        native_id,
    })
}

/// A managed database: its configuration only. Its `connection`, `private_connection`,
/// `standby_connection`, `users` (with passwords) and `db_names` are never read.
fn database(d: &Value) -> Option<CloudObject> {
    let native_id = id_of(d, "id")?;
    let nodes = d.get("num_nodes").and_then(Value::as_u64);
    Some(CloudObject {
        kind: kinds::DATABASE.to_owned(),
        name: text(d, "/name").unwrap_or_else(|| native_id.clone()),
        state: state_of(d.get("status").and_then(Value::as_str)).to_owned(),
        facts: facts([
            ("engine", opt(text(d, "/engine"))),
            ("version", opt(text(d, "/version"))),
            ("size", opt(text(d, "/size"))),
            ("nodes", nodes.map_or(Value::Null, Value::from)),
            ("region", opt(text(d, "/region"))),
            ("status", opt(text(d, "/status"))),
            ("standby", nodes.map_or(Value::Null, |n| Value::Bool(n > 1))),
        ]),
        links: Vec::new(),
        tags: tags(d),
        native_id,
    })
}

fn cluster(c: &Value) -> Option<CloudObject> {
    let native_id = id_of(c, "id")?;
    let pools: Vec<Value> = c
        .get("node_pools")
        .and_then(Value::as_array)
        .map(|all| {
            all.iter()
                .map(|p| json!({ "count": p.get("count"), "size": text(p, "/size") }))
                .collect()
        })
        .unwrap_or_default();
    Some(CloudObject {
        kind: kinds::CLUSTER.to_owned(),
        name: text(c, "/name").unwrap_or_else(|| native_id.clone()),
        state: state_of(c.pointer("/status/state").and_then(Value::as_str)).to_owned(),
        facts: facts([
            ("version", opt(text(c, "/version"))),
            ("region", opt(text(c, "/region"))),
            ("pools", Value::Array(pools)),
            ("api_host", opt(text(c, "/endpoint"))),
            ("ha", c.get("ha").cloned().unwrap_or(Value::Null)),
        ]),
        links: Vec::new(),
        tags: tags(c),
        native_id,
    })
}

/// The records of a zone file (RFC 1035 §5.1), each as its words: one per entry, an entry that
/// goes on over lines inside parentheses (an SOA, a long TXT) counted once; comments (`;`
/// outside quotes), blank lines and directives (`$ORIGIN`, `$TTL`) are not records. A quoted
/// text is one `""` word: its content is never read.
fn zone_records(file: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut entry: Vec<String> = Vec::new();
    let mut open = 0_usize;
    for line in file.lines() {
        let mut words = String::new();
        let (mut quoted, mut escaped) = (false, false);
        for c in line.chars() {
            if quoted {
                match (escaped, c) {
                    (true, _) => escaped = false,
                    (false, '\\') => escaped = true,
                    (false, '"') => quoted = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => {
                    quoted = true;
                    words.push_str(" \"\" ");
                }
                ';' => break,
                '(' => {
                    open += 1;
                    words.push(' ');
                }
                ')' => {
                    open = open.saturating_sub(1);
                    words.push(' ');
                }
                _ => words.push(c),
            }
        }
        entry.extend(words.split_whitespace().map(str::to_owned));
        if open == 0 {
            if entry.first().is_some_and(|w| !w.starts_with('$')) {
                records.push(std::mem::take(&mut entry));
            }
            entry.clear();
        }
    }
    if entry.first().is_some_and(|w| !w.starts_with('$')) {
        records.push(entry);
    }
    records
}

/// A zone: its record count and name servers read from its zone file (records are never
/// changed, and no record's data is kept).
fn zone(z: &Value) -> Option<CloudObject> {
    let name = text(z, "/name")?;
    let file = z
        .get("zone_file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let records = zone_records(file);
    let mut name_servers: Vec<String> = records
        .iter()
        .filter(|r| r.iter().any(|t| t.eq_ignore_ascii_case("NS")))
        .filter_map(|r| r.last())
        .map(|ns| ns.trim_end_matches('.').to_owned())
        .collect();
    name_servers.sort();
    name_servers.dedup();
    Some(CloudObject {
        kind: kinds::ZONE.to_owned(),
        name: name.clone(),
        state: "unknown".to_owned(),
        facts: facts([
            ("name", Value::String(name.clone())),
            ("records", json!(records.len())),
            ("name_servers", json!(name_servers)),
            ("ttl", z.get("ttl").cloned().unwrap_or(Value::Null)),
        ]),
        links: Vec::new(),
        tags: Vec::new(),
        native_id: name,
    })
}

/// One answer object of `kind` as a cloud object.
fn object_of(kind: &str, value: &Value) -> Option<CloudObject> {
    match kind {
        kinds::SERVER => server(value),
        kinds::SNAPSHOT => snapshots::object(value),
        kinds::VOLUME => volume(value),
        kinds::ADDRESS => address(value),
        kinds::FIREWALL => firewall(value),
        kinds::BALANCER => balancer(value),
        kinds::DATABASE => database(value),
        kinds::CLUSTER => cluster(value),
        kinds::ZONE => zone(value),
        _ => None,
    }
}

#[async_trait]
impl CloudInventory for DigitalOcean {
    fn kinds(&self) -> Vec<&'static str> {
        let mut kinds = KINDS.to_vec();
        if self.snapshot_inventory {
            kinds.push(kinds::SNAPSHOT);
        }
        kinds
    }

    fn rate_budget(&self) -> InventoryBudget {
        BUDGET
    }

    async fn whoami(&self, credentials: &Credentials) -> Result<CloudAccountInfo, CloudError> {
        let body = self
            .read(credentials, "/v2/account")
            .await
            .map_err(|error| {
                if self.snapshot_inventory {
                    snapshots::safe_error(error)
                } else {
                    error
                }
            })?;
        let id = text(&body, "/account/team/uuid")
            .or_else(|| text(&body, "/account/uuid"))
            .ok_or_else(|| CloudError::Invalid("the account answer has no id".into()))?;
        let name =
            text(&body, "/account/team/name").unwrap_or_else(|| "DigitalOcean account".into());
        Ok(CloudAccountInfo { id, name })
    }

    async fn list(
        &self,
        credentials: &Credentials,
        kind: &str,
        page: Option<&str>,
    ) -> Result<InventoryPage, CloudError> {
        let endpoint = endpoint(kind).ok_or_else(|| CloudError::Unsupported(kind.to_owned()))?;
        if kind == kinds::SNAPSHOT {
            return self.snapshot_page(credentials, endpoint.list, page).await;
        }
        let page = match page {
            None => 1,
            Some(token) => token
                .parse::<u32>()
                .ok()
                .filter(|p| (1..=MAX_PAGE).contains(p))
                .ok_or_else(|| CloudError::Invalid(format!("page `{token}`")))?,
        };
        let per_page = if kind == kinds::ZONE {
            self.per_page.min(ZONE_PER_PAGE)
        } else {
            self.per_page
        };
        let body = self
            .read(
                credentials,
                &format!("{}?page={page}&per_page={per_page}", endpoint.list),
            )
            .await?;
        Ok(InventoryPage {
            objects: listed(kind, endpoint.many, &body)?,
            next: next_page(&body, page)?,
            calls: 1,
        })
    }

    async fn describe(
        &self,
        credentials: &Credentials,
        kind: &str,
        native_id: &str,
    ) -> Result<Option<CloudObject>, CloudError> {
        let endpoint = endpoint(kind).ok_or_else(|| CloudError::Unsupported(kind.to_owned()))?;
        if kind == kinds::SNAPSHOT {
            return self
                .snapshot_detail(credentials, endpoint.list, native_id)
                .await;
        }
        if !path_safe(native_id) {
            return Err(CloudError::Invalid("not an id of this provider".into()));
        }
        match self
            .read(credentials, &format!("{}/{native_id}", endpoint.list))
            .await
        {
            Ok(body) => Ok(body.get(endpoint.one).and_then(|o| object_of(kind, o))),
            Err(CloudError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// The objects of a listing answer of `kind` (for the plugin's tests on recorded answers).
#[must_use]
pub fn objects_of(kind: &str, answer: &Value) -> Vec<CloudObject> {
    endpoint(kind)
        .and_then(|e| answer.get(e.many).and_then(Value::as_array))
        .map(|all| all.iter().filter_map(|o| object_of(kind, o)).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::{Number, json};

    use ever_one_account_api::kinds;
    use ever_one_cloud_api::inventory::CloudError;

    use super::{cents, listed, next_page, path_safe, state_of, zone_records};

    #[test]
    fn the_next_page_is_a_number_never_an_address() {
        let body = json!({ "links": { "pages": {
            "next": "https://api.digitalocean.com/v2/droplets?page=3&per_page=2" } } });
        assert_eq!(next_page(&body, 2).unwrap().as_deref(), Some("3"));
        // An address elsewhere gives only its page number; nothing at that host is called.
        let elsewhere =
            json!({ "links": { "pages": { "next": "http://169.254.169.254/?page=2" } } });
        assert_eq!(next_page(&elsewhere, 1).unwrap().as_deref(), Some("2"));
        // No next page: no `links`, no `pages`, no `next`, or a `null` one.
        for none in [
            json!({}),
            json!({ "links": {} }),
            json!({ "links": { "pages": {} } }),
            json!({ "links": { "pages": { "next": null } } }),
        ] {
            assert_eq!(next_page(&none, 1).unwrap(), None, "{none}");
        }
    }

    /// A `next` that names no usable page is `Invalid`, never the end of the
    /// listing (it was read as the end, and the rest of the kind as gone).
    #[test]
    fn a_next_link_without_a_usable_page_is_invalid() {
        for next in [
            json!("https://x/?page=1"),
            json!("https://x/?page=2"),
            json!("https://x/?per_page=2"),
            json!("https://x/?page=two"),
            json!("https://x/?page=100001"),
            json!("/v2/droplets?page=3"),
            json!(3),
            json!({ "page": 3 }),
        ] {
            let body = json!({ "links": { "pages": { "next": next } } });
            assert!(
                matches!(next_page(&body, 2), Err(CloudError::Invalid(_))),
                "{next}"
            );
        }
    }

    /// A listing answer without the kind's list is `Invalid` (the kind fails
    /// and keeps its earlier items); an explicit `null` is an empty list. Control: a real empty
    /// list is empty, and a list is read.
    #[test]
    fn a_listing_without_its_list_is_invalid() {
        for body in [
            json!({ "message": "down for maintenance" }),
            json!({ "droplet": [] }),
            json!({ "droplets": {} }),
            json!({ "droplets": "none" }),
            json!([]),
            json!("maintenance"),
            json!(null),
        ] {
            assert!(
                matches!(
                    listed(kinds::SERVER, "droplets", &body),
                    Err(CloudError::Invalid(_))
                ),
                "{body}"
            );
        }
        assert!(
            listed(kinds::SERVER, "droplets", &json!({ "droplets": null }))
                .unwrap()
                .is_empty()
        );
        assert!(
            listed(kinds::SERVER, "droplets", &json!({ "droplets": [] }))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            listed(
                kinds::SERVER,
                "droplets",
                &json!({ "droplets": [ { "id": 1, "name": "web" } ] })
            )
            .unwrap()
            .len(),
            1
        );
    }

    /// Records are counted, not lines. A record over several lines in
    /// parentheses is one; comments, blank lines and directives are none; a record whose owner is
    /// left out (a leading space) is its own; a quoted `NS` is not a name server.
    #[test]
    fn zone_records_are_counted_as_records() {
        let file = "$ORIGIN example.test.\n$TTL 1800\n; the zone\n\
                    example.test. IN SOA ns1.example.test. hostmaster.example.test. (\n\
                    \x20   2026111401 ; serial\n    10800 3600 604800\n    1800 )\n\n\
                    example.test. 1800 IN NS ns1.example.test.\n\
                    \x20             1800 IN NS ns2.example.test. ; second\n\
                    example.test. 300 IN TXT \"v=spf1 NS ; not a comment\" \n\
                    dkim._domainkey 300 IN TXT ( \"part one\"\n    \"part two\" )\n\
                    www 3600 IN CNAME example.test.\n";
        let records = zone_records(file);
        assert_eq!(records.len(), 6, "{records:?}");
        let name_servers: Vec<&String> = records
            .iter()
            .filter(|r| r.iter().any(|w| w.eq_ignore_ascii_case("NS")))
            .filter_map(|r| r.last())
            .collect();
        assert_eq!(name_servers, ["ns1.example.test.", "ns2.example.test."]);
        // Control: one record a line, as the recorded answer has them.
        assert_eq!(
            zone_records("$TTL 1800\na. IN A 203.0.113.1\nb. IN A 203.0.113.2\n").len(),
            2
        );
    }

    #[test]
    fn money_is_read_from_digits_and_ids_must_be_path_safe() {
        let n = |s: &str| serde_json::from_str::<Number>(s).unwrap();
        assert_eq!(cents(&n("24")), Some(2400));
        assert_eq!(cents(&n("24.0")), Some(2400));
        assert_eq!(cents(&n("6.5")), Some(650));
        assert_eq!(cents(&n("0.01")), Some(1));
        assert!(
            path_safe("3164444")
                && path_safe("example.com")
                && path_safe("9cc10173-e9ea-4176-9dbc-a4cee4c4ff30")
        );
        assert!(
            !path_safe("../account") && !path_safe("a/b") && !path_safe("") && !path_safe("x?y")
        );
        assert_eq!(state_of(Some("active")), "running");
        assert_eq!(state_of(Some("off")), "stopped");
        assert_eq!(state_of(None), "unknown");
    }
}
