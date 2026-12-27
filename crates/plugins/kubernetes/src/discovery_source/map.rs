//! What a cluster's API objects become in an inventory: pure functions over the objects as the
//! API server answered them, so every rule here is tested on recorded objects.
//!
//! Configuration facts only, never a value a person did not mean to publish: a pod template's
//! images and container names are read, its environment, arguments and mounted secrets are
//! not; a release is read from its record's **labels**, never its data; a label is kept with its
//! value only under the allow-listed prefixes ([`KEPT_LABELS`]), every other label by name only.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use ever_one_discovery_api::exposure::{self, ATTR as EXPOSURE, Exposure};
use ever_one_discovery_api::inventory::{Item, Level, Note, Role, State, class, key_of, rel};
use ever_one_discovery_api::{kinds, redact};
use ever_one_probe_roles::signatures::{SIGNATURES, Signature, lookup, tag_version};
use serde_json::{Map, Value, json};

/// A `Deployment`, `StatefulSet` or `DaemonSet`.
pub(crate) const WORKLOAD: &str = "k8s.workload";
/// A Helm release.
pub(crate) const RELEASE: &str = "k8s.release";
/// An `Ingress` or a Gateway API `HTTPRoute`.
pub(crate) const ROUTE: &str = "k8s.route";
/// A `CronJob`.
pub(crate) const JOB: &str = "k8s.job";
/// A `PersistentVolumeClaim`.
pub(crate) const CLAIM: &str = "k8s.claim";

/// The probe (resource family) that reads workloads.
pub(crate) const P_WORKLOADS: &str = "k8s.workloads";
/// The probe that reads Helm release records.
pub(crate) const P_RELEASES: &str = "k8s.releases";
/// The probe that reads routes (and the Services behind them).
pub(crate) const P_ROUTES: &str = "k8s.routes";
/// The probe that reads scheduled jobs.
pub(crate) const P_JOBS: &str = "k8s.jobs";
/// The probe that reads volume claims.
pub(crate) const P_CLAIMS: &str = "k8s.claims";

/// The label prefix of Ever One's own objects: an object carrying it is One's, not adoptable.
pub(crate) const ONE_PREFIX: &str = "one.ever.co/";

/// The label prefixes whose keys **and values** an item keeps in `labels`; every other label is
/// listed by name only in `label_names`.
pub(crate) const KEPT_LABELS: &[&str] = &["app.kubernetes.io/", "helm.sh/chart"];

/// The note a workload carries while fewer replicas are ready than it asks for (the counts are
/// the note's data, not facts: they change without the workload changing).
pub(crate) const DEGRADED: &str = "workload.degraded";

/// The longest label value kept.
const MAX_LABEL_VALUE: usize = 200;
/// The most label names listed.
const MAX_LABEL_NAMES: usize = 50;
/// The most entries of one list fact (images, hosts, paths, claims).
const MAX_LIST: usize = 50;
/// The longest text fact (an image reference, a path).
const MAX_TEXT: usize = 300;
/// The most bytes an item's facts take: below the inventory's bound
/// ([`ever_one_discovery_api::inventory::MAX_ATTRS_BYTES`]), so one large object never makes a
/// whole scan invalid.
const MAX_ATTRS: usize = 28 * 1024;
/// The longest item name (the inventory's bound; a Kubernetes name may be longer).
const MAX_NAME: usize = 200;

fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Keeps an item's facts inside [`MAX_ATTRS`]: the largest facts go first, and `trimmed` names
/// them, so a person sees that something was left out.
fn fit(item: &mut Item) {
    let size = |attrs: &BTreeMap<String, Value>| serde_json::to_vec(attrs).map_or(0, |b| b.len());
    let mut trimmed = Vec::new();
    while size(&item.attrs) > MAX_ATTRS {
        let Some(largest) = item
            .attrs
            .iter()
            .max_by_key(|(_, v)| serde_json::to_vec(v).map_or(0, |b| b.len()))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        item.attrs.remove(&largest);
        trimmed.push(Value::from(largest));
    }
    if !trimmed.is_empty() {
        item.attrs
            .insert("trimmed".to_owned(), Value::Array(trimmed));
    }
}

fn text<'a>(object: &'a Value, pointer: &str) -> Option<&'a str> {
    object.pointer(pointer).and_then(Value::as_str)
}

/// `(namespace, name)` of an object; `None` when either is missing.
pub(crate) fn place(object: &Value) -> Option<(&str, &str)> {
    let namespace = text(object, "/metadata/namespace").filter(|n| !n.is_empty())?;
    let name = text(object, "/metadata/name").filter(|n| !n.is_empty())?;
    Some((namespace, name))
}

fn string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    value
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn labels(object: &Value) -> BTreeMap<String, String> {
    string_map(object.pointer("/metadata/labels"))
}

fn annotations(object: &Value) -> BTreeMap<String, String> {
    string_map(object.pointer("/metadata/annotations"))
}

/// The object carries Ever One's own labels.
pub(crate) fn managed(object: &Value) -> bool {
    labels(object).keys().any(|k| k.starts_with(ONE_PREFIX))
}

/// The kept labels (values without user-info, at most [`MAX_LABEL_VALUE`] characters) and the
/// sorted names of the others.
fn split_labels(labels: &BTreeMap<String, String>) -> (Map<String, Value>, Vec<Value>) {
    let mut kept = Map::new();
    let mut names = Vec::new();
    for (key, value) in labels {
        if KEPT_LABELS.iter().any(|prefix| key.starts_with(prefix)) {
            kept.insert(
                key.clone(),
                Value::from(cut(&redact::url(value), MAX_LABEL_VALUE)),
            );
        } else if names.len() < MAX_LABEL_NAMES {
            names.push(Value::from(key.as_str()));
        }
    }
    (kept, names)
}

/// Adds `labels` and `label_names` to `item` when there are any.
fn with_labels(mut item: Item, object: &Value) -> Item {
    let (kept, names) = split_labels(&labels(object));
    if !kept.is_empty() {
        item = item.attr("labels", Value::Object(kept));
    }
    if !names.is_empty() {
        item = item.attr("label_names", Value::Array(names));
    }
    item
}

/// The Helm release an object belongs to, as `(namespace, name)`: Helm's own annotations, else
/// the conventional labels of an object Helm manages (in the object's namespace).
pub(crate) fn release_of(object: &Value) -> Option<(String, String)> {
    let notes = annotations(object);
    if let Some(name) = notes.get("meta.helm.sh/release-name") {
        let namespace = notes
            .get("meta.helm.sh/release-namespace")
            .map(String::as_str)
            .or_else(|| text(object, "/metadata/namespace"))?;
        return Some((namespace.to_owned(), name.clone()));
    }
    let labels = labels(object);
    if labels
        .get("app.kubernetes.io/managed-by")
        .is_some_and(|m| m.eq_ignore_ascii_case("helm"))
    {
        let name = labels.get("app.kubernetes.io/instance")?;
        let namespace = text(object, "/metadata/namespace")?;
        return Some((namespace.to_owned(), name.clone()));
    }
    None
}

/// The key of the release `namespace/name`.
pub(crate) fn release_key(namespace: &str, name: &str) -> String {
    key_of(RELEASE, &format!("{namespace}/{name}"))
}

/// The key of the claim `namespace/name`.
pub(crate) fn claim_key(namespace: &str, name: &str) -> String {
    key_of(CLAIM, &format!("{namespace}/{name}"))
}

/// The images a pod spec runs (its containers and init containers): references only, sorted, at
/// most [`MAX_LIST`].
fn images(pod: &Value) -> Vec<String> {
    let mut out = BTreeSet::new();
    for list in ["/initContainers", "/containers"] {
        for container in pod
            .pointer(list)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(image) = container.get("image").and_then(Value::as_str) {
                out.insert(cut(image.trim(), MAX_TEXT));
            }
        }
    }
    out.into_iter().take(MAX_LIST).collect()
}

/// The names of a pod spec's containers (not its init containers).
fn container_names(pod: &Value) -> Vec<String> {
    pod.pointer("/containers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_owned))
        .take(MAX_LIST)
        .collect()
}

/// The claims a pod spec mounts by name.
fn claims_of(pod: &Value) -> Vec<String> {
    let mut out = BTreeSet::new();
    for volume in pod
        .pointer("/volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(claim) = volume
            .pointer("/persistentVolumeClaim/claimName")
            .and_then(Value::as_str)
        {
            out.insert(claim.to_owned());
        }
    }
    out.into_iter().take(MAX_LIST).collect()
}

/// What a workload's images say it is: the first image the signature table knows as a database
/// or a cache, else the first it knows at all, else somebody's application.
fn role_of(images: &[String]) -> Role {
    let known: Vec<(&String, &'static Signature)> = images
        .iter()
        .filter_map(|image| lookup(image).map(|s| (image, s)))
        .collect();
    let data = known
        .iter()
        .find(|(_, s)| s.class == class::DATABASE || s.class == class::CACHE);
    match data.or_else(|| known.first()) {
        Some((image, signature)) => Role {
            class: signature.class.to_owned(),
            product: Some(signature.product.to_owned()),
            version: tag_version(image),
            confidence: signature.confidence,
        },
        None => Role {
            class: class::APP.to_owned(),
            product: None,
            version: None,
            confidence: 40,
        },
    }
}

fn number(object: &Value, pointer: &str) -> Option<u64> {
    object.pointer(pointer).and_then(Value::as_u64)
}

/// A workload as the scan maps it, with what linking needs and the item does not carry.
#[derive(Debug, Clone)]
pub(crate) struct Workload {
    pub(crate) item: Item,
    pub(crate) namespace: String,
    pub(crate) name: String,
    /// The pod template's labels (a Service's selector is matched against them).
    pub(crate) pod_labels: BTreeMap<String, String>,
    /// A `StatefulSet`'s claim templates.
    pub(crate) claim_templates: Vec<String>,
    /// Its pods listen on their node's own addresses: `hostNetwork`, or a container port with a
    /// `hostPort` (spec 080: the node's firewall decides, so the verdict is `unknown`).
    pub(crate) on_host: bool,
}

/// Whether the pod template `pod` listens on its node's own addresses: `hostNetwork: true`, or a
/// container (or init container) port with a `hostPort`.
fn on_host(pod: &Value) -> bool {
    let host_port = |container: &Value| {
        container
            .get("ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|port| {
                port.get("hostPort")
                    .and_then(Value::as_u64)
                    .is_some_and(|p| p > 0)
            })
    };
    pod.get("hostNetwork").and_then(Value::as_bool) == Some(true)
        || ["containers", "initContainers"].iter().any(|list| {
            pod.get(list)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(host_port)
        })
}

/// A `Deployment`, `StatefulSet` or `DaemonSet` (`kind`) as an item: key
/// `k8s.workload:<namespace>/<kind>/<name>`; state from readiness (no replica asked for:
/// stopped; all ready: running; none ready: failed; some: running with [`DEGRADED`]).
pub(crate) fn workload(kind: &str, object: &Value) -> Option<Workload> {
    let (namespace, name) = place(object)?;
    let pod = object
        .pointer("/spec/template/spec")
        .unwrap_or(&Value::Null);
    let (desired, ready) = if kind == "DaemonSet" {
        (
            number(object, "/status/desiredNumberScheduled").unwrap_or(0),
            number(object, "/status/numberReady").unwrap_or(0),
        )
    } else {
        (
            number(object, "/spec/replicas").unwrap_or(1),
            number(object, "/status/readyReplicas").unwrap_or(0),
        )
    };
    let state = if desired == 0 {
        State::Stopped
    } else if ready >= desired {
        State::Running
    } else if ready == 0 {
        State::Failed
    } else {
        State::Running
    };
    let images = images(pod);
    let claims = claims_of(pod);
    let release = release_of(object);
    let mut item = Item::new(WORKLOAD, &format!("{namespace}/{kind}/{name}"), name)
        .in_state(state)
        .attr("namespace", namespace)
        .attr("kind", kind)
        .attr("images", json!(images))
        .attr("containers", json!(container_names(pod)));
    if kind != "DaemonSet" {
        item = item.attr("replicas", desired);
    }
    if !claims.is_empty() {
        item = item.attr("claims", json!(claims));
    }
    if let Some((rns, rname)) = &release {
        item = item
            .attr("release", format!("{rns}/{rname}"))
            .link(rel::PART_OF, release_key(rns, rname));
    }
    for claim in &claims {
        item.add_link(rel::MOUNTS, claim_key(namespace, claim));
    }
    item = with_labels(item, object);
    item.managed = managed(object);
    item.role = Some(role_of(&images));
    P_WORKLOADS.clone_into(&mut item.probe);
    if desired > 0 && ready > 0 && ready < desired {
        item.note(
            Note::new(DEGRADED, Level::Warning)
                .with("ready", ready)
                .with("desired", desired),
        );
    }
    let claim_templates = object
        .pointer("/spec/volumeClaimTemplates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| text(t, "/metadata/name").map(str::to_owned))
        .take(MAX_LIST)
        .collect();
    Some(Workload {
        item,
        namespace: namespace.to_owned(),
        name: name.to_owned(),
        pod_labels: string_map(object.pointer("/spec/template/metadata/labels")),
        claim_templates,
        on_host: on_host(pod),
    })
}

/// Helm releases from the **labels** of their release records (Secrets labelled `owner=helm`,
/// as a metadata-only list answers them): one item per release, at its newest revision. Only
/// `metadata.namespace` and `metadata.labels` are read; a record's data is never looked at.
pub(crate) fn releases(records: &[Value]) -> Vec<Item> {
    let mut newest: BTreeMap<(String, String), (u64, String)> = BTreeMap::new();
    for record in records {
        let Some(namespace) = text(record, "/metadata/namespace") else {
            continue;
        };
        let labels = labels(record);
        if labels.get("owner").map(String::as_str) != Some("helm") {
            continue;
        }
        let Some(name) = labels.get("name").filter(|n| !n.is_empty()) else {
            continue;
        };
        let revision = labels
            .get("version")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let status = labels.get("status").cloned().unwrap_or_default();
        let entry = newest
            .entry((namespace.to_owned(), name.clone()))
            .or_insert((0, String::new()));
        if revision >= entry.0 {
            *entry = (revision, status);
        }
    }
    newest
        .into_iter()
        .map(|((namespace, name), (revision, status))| {
            let state = match status.as_str() {
                "deployed" => State::Running,
                "failed" => State::Failed,
                "uninstalled" | "uninstalling" => State::Stopped,
                _ => State::Unknown,
            };
            let mut item = Item::new(RELEASE, &format!("{namespace}/{name}"), name.as_str())
                .in_state(state)
                .attr("namespace", namespace.as_str())
                .attr("revision", revision)
                .attr("status", cut(&status, 40));
            P_RELEASES.clone_into(&mut item.probe);
            item
        })
        .collect()
}

/// A Service, as linking and the databases' verdicts need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Service {
    pub(crate) namespace: String,
    pub(crate) name: String,
    pub(crate) selector: BTreeMap<String, String>,
    /// `ClusterIP`, `NodePort`, `LoadBalancer`, `ExternalName`.
    pub(crate) kind: String,
    /// What a load balancer's `loadBalancerSourceRanges` admit.
    pub(crate) ranges: Ranges,
    /// A load balancer has an address (`status.loadBalancer.ingress` is not empty).
    pub(crate) ingress: bool,
    /// A load balancer also opens its ports on every node, and its source ranges do not filter
    /// them: unless `allocateLoadBalancerNodePorts` is `false` and no port names a `nodePort`
    /// (one asked for by hand, or left from before the flag was turned off, stays open).
    pub(crate) node_ports: bool,
    /// How far its `externalIPs` reach, when it names any: every node takes its ports there.
    pub(crate) external: Option<Exposure>,
}

/// What a load balancer's `loadBalancerSourceRanges` admit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ranges {
    /// None named: everyone.
    None,
    /// Every entry is a range narrower than everything: an address and a prefix length above 0.
    Narrow,
    /// An entry admits everyone (`0.0.0.0/0`, `::/0`: a prefix length of 0) or is no range at all,
    /// which is read as everyone (never under-report).
    Everyone,
}

/// A Service object, for linking and the databases' verdicts (it is not an item).
pub(crate) fn service(object: &Value) -> Option<Service> {
    let (namespace, name) = place(object)?;
    Some(Service {
        namespace: namespace.to_owned(),
        name: name.to_owned(),
        selector: string_map(object.pointer("/spec/selector")),
        kind: text(object, "/spec/type").unwrap_or("ClusterIP").to_owned(),
        ranges: source_ranges(object),
        ingress: non_empty(object, "/status/loadBalancer/ingress"),
        node_ports: object
            .pointer("/spec/allocateLoadBalancerNodePorts")
            .and_then(Value::as_bool)
            != Some(false)
            || names_a_node_port(object),
        external: external_ips(object),
    })
}

/// Whether a port of the Service `object` names a node port (`spec.ports[].nodePort` above 0).
fn names_a_node_port(object: &Value) -> bool {
    object
        .pointer("/spec/ports")
        .and_then(Value::as_array)
        .is_some_and(|ports| {
            ports.iter().any(|port| {
                port.get("nodePort")
                    .and_then(Value::as_u64)
                    .is_some_and(|node_port| node_port > 0)
            })
        })
}

/// What the `loadBalancerSourceRanges` of the Service `object` admit.
fn source_ranges(object: &Value) -> Ranges {
    let Some(list) = object
        .pointer("/spec/loadBalancerSourceRanges")
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
    else {
        return Ranges::None;
    };
    let narrow = list.iter().all(|range| {
        range
            .as_str()
            .and_then(prefix_length)
            .is_some_and(|l| l > 0)
    });
    if narrow {
        Ranges::Narrow
    } else {
        Ranges::Everyone
    }
}

/// The prefix length of `text` when it is a range (`<address>/<length>`, the length within the
/// address's family).
fn prefix_length(text: &str) -> Option<u8> {
    let (address, length) = text.trim().split_once('/')?;
    let address: IpAddr = address.parse().ok()?;
    let length: u8 = length.parse().ok()?;
    let most = if address.is_ipv4() { 32 } else { 128 };
    (length <= most).then_some(length)
}

/// How far the `externalIPs` of the Service `object` reach, when it names any: the widest of its
/// addresses, judged by address (a public one `public`, a private or shared one `private`, one
/// that is no address `unknown`).
fn external_ips(object: &Value) -> Option<Exposure> {
    let ips = object
        .pointer("/spec/externalIPs")
        .and_then(Value::as_array)
        .filter(|ips| !ips.is_empty())?;
    Some(
        ips.iter()
            .map(|ip| {
                ip.as_str()
                    .map_or(Exposure::Unknown, |ip| match exposure::scope_of_text(ip) {
                        "loopback" => Exposure::Local,
                        "private" => Exposure::Private,
                        "public" => Exposure::Public,
                        _ => Exposure::Unknown,
                    })
            })
            .fold(Exposure::Local, Exposure::max),
    )
}

/// Where a scan read the Services whole (spec 080): only there does a database that no Service
/// publishes count as `private`; anywhere else its verdict is `unknown` (never under-report).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServicesRead {
    /// One list of the whole cluster, not cut short.
    Cluster,
    /// Each of these namespaces, every one answered and none cut short.
    Namespaces(BTreeSet<String>),
    /// Not read whole: forbidden, failed, out of time, cut short, or not asked for.
    Not,
}

impl ServicesRead {
    /// Whether the Services of `namespace` were read whole.
    pub(crate) fn covers(&self, namespace: &str) -> bool {
        match self {
            Self::Cluster => true,
            Self::Namespaces(read) => read.contains(namespace),
            Self::Not => false,
        }
    }
}

/// Whether the array at `pointer` holds anything.
fn non_empty(object: &Value, pointer: &str) -> bool {
    object
        .pointer(pointer)
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
}

/// A route as the scan maps it, with the Services it sends traffic to.
#[derive(Debug, Clone)]
pub(crate) struct Route {
    pub(crate) item: Item,
    /// `(namespace, service)` of each backend.
    pub(crate) backends: BTreeSet<(String, String)>,
}

fn route_item(namespace: &str, api: &str, name: &str, object: &Value) -> Item {
    let kind = if api == "gateway" {
        "httproute"
    } else {
        "ingress"
    };
    let mut item = Item::new(ROUTE, &format!("{namespace}/{kind}/{name}"), name)
        .attr("namespace", namespace)
        .attr("api", api);
    if let Some((rns, rname)) = release_of(object) {
        item = item
            .attr("release", format!("{rns}/{rname}"))
            .link(rel::PART_OF, release_key(&rns, &rname));
    }
    item = with_labels(item, object);
    item.managed = managed(object);
    P_ROUTES.clone_into(&mut item.probe);
    item
}

fn port_of(port: Option<&Value>) -> Value {
    match port {
        Some(Value::Object(p)) => p
            .get("number")
            .or_else(|| p.get("name"))
            .cloned()
            .unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

/// An `Ingress`: its class, hosts, paths with the Service and port each goes to, and the hosts
/// it terminates TLS for (names only: a TLS Secret is never read).
pub(crate) fn ingress(object: &Value) -> Option<Route> {
    let (namespace, name) = place(object)?;
    let spec = object.get("spec").unwrap_or(&Value::Null);
    let mut hosts = BTreeSet::new();
    let mut paths = Vec::new();
    let mut backends = BTreeSet::new();
    let mut backend = |service: &Value| -> Option<(String, Value)> {
        let svc = service.get("name").and_then(Value::as_str)?;
        backends.insert((namespace.to_owned(), svc.to_owned()));
        Some((svc.to_owned(), port_of(service.get("port"))))
    };
    if let Some((svc, port)) = spec
        .pointer("/defaultBackend/service")
        .and_then(&mut backend)
    {
        paths.push(json!({ "host": "*", "path": "/", "service": svc, "port": port }));
    }
    for rule in spec
        .get("rules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let host = rule.get("host").and_then(Value::as_str).unwrap_or("*");
        hosts.insert(cut(host, MAX_TEXT));
        for path in rule
            .pointer("/http/paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let at = path.get("path").and_then(Value::as_str).unwrap_or("/");
            if let Some((svc, port)) = path.pointer("/backend/service").and_then(&mut backend)
                && paths.len() < MAX_LIST
            {
                paths.push(json!({ "host": host, "path": cut(at, MAX_TEXT),
                                   "service": svc, "port": port }));
            }
        }
    }
    let tls: BTreeSet<String> = spec
        .get("tls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|t| {
            t.get("hosts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|h| h.as_str().map(|h| cut(h, MAX_TEXT)))
        .collect();
    let class = text(spec, "/ingressClassName").or_else(|| {
        object
            .pointer("/metadata/annotations/kubernetes.io~1ingress.class")
            .and_then(Value::as_str)
    });
    let mut item = route_item(namespace, "ingress", name, object)
        .attr(
            "hosts",
            json!(hosts.into_iter().take(MAX_LIST).collect::<Vec<_>>()),
        )
        .attr("paths", Value::Array(paths));
    if let Some(class) = class {
        item = item.attr("class", class);
    }
    if !tls.is_empty() {
        item = item.attr(
            "tls",
            json!(tls.into_iter().take(MAX_LIST).collect::<Vec<_>>()),
        );
    }
    Some(Route { item, backends })
}

/// A Gateway API `HTTPRoute`: hostnames, the Gateways it attaches to, and per rule the paths and
/// the Services it sends them to.
pub(crate) fn http_route(object: &Value) -> Option<Route> {
    let (namespace, name) = place(object)?;
    let spec = object.get("spec").unwrap_or(&Value::Null);
    let hosts: Vec<String> = spec
        .get("hostnames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|h| h.as_str().map(|h| cut(h, MAX_TEXT)))
        .take(MAX_LIST)
        .collect();
    let parents: Vec<String> = spec
        .get("parentRefs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let gateway = p.get("name").and_then(Value::as_str)?;
            let ns = p
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or(namespace);
            Some(format!("{ns}/{gateway}"))
        })
        .take(MAX_LIST)
        .collect();
    let mut paths = Vec::new();
    let mut backends = BTreeSet::new();
    for rule in spec
        .get("rules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let mut at: Vec<String> = rule
            .get("matches")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|m| m.pointer("/path/value").and_then(Value::as_str))
            .map(|p| cut(p, MAX_TEXT))
            .collect();
        if at.is_empty() {
            at.push("/".to_owned());
        }
        for backend in rule
            .get("backendRefs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let is_service = backend
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("Service")
                == "Service"
                && backend
                    .get("group")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty();
            let Some(svc) = backend.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !is_service {
                continue;
            }
            let ns = backend
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or(namespace);
            backends.insert((ns.to_owned(), svc.to_owned()));
            for path in &at {
                if paths.len() < MAX_LIST {
                    paths.push(json!({ "path": path, "service": svc,
                                       "port": port_of(backend.get("port")) }));
                }
            }
        }
    }
    let item = route_item(namespace, "gateway", name, object)
        .attr("hosts", json!(hosts))
        .attr("parents", json!(parents))
        .attr("paths", Value::Array(paths));
    Some(Route { item, backends })
}

/// A `CronJob`: its schedule, whether it is suspended, and the images it runs.
pub(crate) fn cron_job(object: &Value) -> Option<Item> {
    let (namespace, name) = place(object)?;
    let spec = object.get("spec").unwrap_or(&Value::Null);
    let suspended = spec
        .get("suspend")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pod = spec
        .pointer("/jobTemplate/spec/template/spec")
        .unwrap_or(&Value::Null);
    let mut item = Item::new(JOB, &format!("{namespace}/{name}"), name)
        .in_state(if suspended {
            State::Stopped
        } else {
            State::Running
        })
        .attr("namespace", namespace)
        .attr("schedule", text(spec, "/schedule").map(|s| cut(s, 100)))
        .attr("suspend", suspended)
        .attr("images", json!(images(pod)));
    if let Some(zone) = text(spec, "/timeZone") {
        item = item.attr("time_zone", cut(zone, 64));
    }
    for claim in claims_of(pod) {
        item.add_link(rel::MOUNTS, claim_key(namespace, &claim));
    }
    if let Some((rns, rname)) = release_of(object) {
        item = item
            .attr("release", format!("{rns}/{rname}"))
            .link(rel::PART_OF, release_key(&rns, &rname));
    }
    item = with_labels(item, object);
    item.managed = managed(object);
    P_JOBS.clone_into(&mut item.probe);
    Some(item)
}

/// A `PersistentVolumeClaim`: its storage class, the size it asks for, its access modes and the
/// volume it is bound to.
pub(crate) fn claim(object: &Value) -> Option<Item> {
    let (namespace, name) = place(object)?;
    let spec = object.get("spec").unwrap_or(&Value::Null);
    let phase = text(object, "/status/phase").unwrap_or("");
    let mut item = Item::new(CLAIM, &format!("{namespace}/{name}"), name)
        .in_state(if phase == "Lost" {
            State::Failed
        } else {
            State::Unknown
        })
        .attr("namespace", namespace)
        .attr("storage_class", text(spec, "/storageClassName"))
        .attr("size", text(spec, "/resources/requests/storage"))
        .attr(
            "access_modes",
            spec.get("accessModes").cloned().unwrap_or(Value::Null),
        )
        .attr("volume", text(spec, "/volumeName"))
        .attr("phase", (!phase.is_empty()).then(|| phase.to_owned()));
    if let Some((rns, rname)) = release_of(object) {
        item = item
            .attr("release", format!("{rns}/{rname}"))
            .link(rel::PART_OF, release_key(&rns, &rname));
    }
    item = with_labels(item, object);
    item.managed = managed(object);
    P_CLAIMS.clone_into(&mut item.probe);
    Some(item)
}

/// Whether `labels` carry every pair of a non-empty `selector`.
fn selects(selector: &BTreeMap<String, String>, labels: &BTreeMap<String, String>) -> bool {
    !selector.is_empty() && selector.iter().all(|(k, v)| labels.get(k) == Some(v))
}

/// Whether `claim` is one of the claims a `StatefulSet` called `set` makes from its template
/// `template` (`<template>-<set>-<ordinal>`).
fn templated(claim: &str, template: &str, set: &str) -> bool {
    claim
        .strip_prefix(template)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_prefix(set))
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|ordinal| !ordinal.is_empty() && ordinal.bytes().all(|b| b.is_ascii_digit()))
}

/// How far a Service makes its pods reachable (spec 080):
///
/// - a load balancer whose source ranges are all narrower than everything is `restricted` only
///   when it opens no node ports (`allocateLoadBalancerNodePorts: false`, and no port names a
///   `nodePort`): the ranges do not filter a node port, so with one it is `unknown`;
/// - a load balancer with no ranges, or with one that admits everyone (or is no range), is
///   `public` once it has an address and `unknown` while it waits for one (it may get one at any
///   time);
/// - a node port is `unknown` (the nodes' firewalls decide);
/// - any other Service stays inside the cluster (`private`);
/// - its `externalIPs`, when it names any, widen that by their addresses.
fn service_exposure(svc: &Service) -> Exposure {
    let by_kind = match svc.kind.as_str() {
        "LoadBalancer" => match svc.ranges {
            Ranges::Narrow if !svc.node_ports => Exposure::Restricted,
            Ranges::None | Ranges::Everyone if svc.ingress => Exposure::Public,
            Ranges::Narrow | Ranges::None | Ranges::Everyone => Exposure::Unknown,
        },
        "NodePort" => Exposure::Unknown,
        _ => Exposure::Private,
    };
    svc.external
        .map_or(by_kind, |external| by_kind.max(external))
}

/// The Services the scan saw that select the pods of `workload`.
fn selecting<'a>(
    workload: &'a Workload,
    services: &'a [Service],
) -> impl Iterator<Item = &'a Service> + 'a {
    services.iter().filter(move |s| {
        s.namespace == workload.namespace && selects(&s.selector, &workload.pod_labels)
    })
}

/// How far a database a workload runs is reachable: the widest of the Services seen that select
/// its pods, from `private` where the scan read the Services whole (`read`; none is
/// `private`), and from `unknown` elsewhere, as a Service it did not see may reach further.
/// What a Service seen proves stands either way: a public load balancer in a read cut short is
/// `public`. Pods on their node's own addresses are at least
/// `unknown`.
fn exposure(workload: &Workload, services: &[Service], read: &ServicesRead) -> Exposure {
    let floor = if read.covers(&workload.namespace) {
        Exposure::Private
    } else {
        Exposure::Unknown
    };
    let by_services = selecting(workload, services)
        .map(service_exposure)
        .fold(floor, Exposure::max);
    if workload.on_host {
        by_services.max(Exposure::Unknown)
    } else {
        by_services
    }
}

/// Whether a database a workload runs is `unknown` for want of a read, not for anything seen: the
/// Services of its namespace were not read whole, no Service seen that selects its pods makes it
/// reachable, and its pods are not on their node's own network (the reason is known there). It then
/// carries the info note `exposure.unread` in place of `port.public`.
fn unread(workload: &Workload, services: &[Service], read: &ServicesRead) -> bool {
    !read.covers(&workload.namespace)
        && !workload.on_host
        && selecting(workload, services).all(|s| service_exposure(s).unreachable())
}

/// Everything a scan read, mapped and linked: routes to the workloads behind their Services,
/// workloads to the claims they mount (a `StatefulSet` to the claims of its templates), a
/// release's chart from its workloads' `helm.sh/chart` label, and a `database` item for every
/// workload whose images the signature table knows as a database or a cache, judged by the
/// Services where they were read whole (`read`).
pub(crate) fn assemble(
    workloads: Vec<Workload>,
    mut releases: Vec<Item>,
    routes: Vec<Route>,
    services: &[Service],
    read: &ServicesRead,
    jobs: Vec<Item>,
    claims: Vec<Item>,
) -> Vec<Item> {
    let mut items = Vec::new();
    let mut workloads = workloads;
    // A `StatefulSet`'s templated claims.
    for w in &mut workloads {
        for template in &w.claim_templates {
            for claim in &claims {
                let ns = claim.text("namespace").unwrap_or("");
                if ns == w.namespace && templated(&claim.name, template, &w.name) {
                    w.item.add_link(rel::MOUNTS, claim.key.clone());
                }
            }
        }
    }
    // A release's chart, from the workloads that are part of it.
    for release in &mut releases {
        let chart = workloads
            .iter()
            .filter(|w| w.item.linked(rel::PART_OF).any(|k| k == release.key))
            .find_map(|w| {
                w.item
                    .attrs
                    .get("labels")
                    .and_then(|l| l.get("helm.sh/chart"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        if let Some(chart) = chart {
            release.attrs.insert("chart".to_owned(), Value::from(chart));
        }
    }
    for mut route in routes {
        for (ns, svc) in &route.backends {
            let Some(service) = services
                .iter()
                .find(|s| &s.namespace == ns && &s.name == svc)
            else {
                continue;
            };
            for w in workloads
                .iter()
                .filter(|w| &w.namespace == ns && selects(&service.selector, &w.pod_labels))
            {
                route.item.add_link(rel::ROUTES_TO, w.item.key.clone());
            }
        }
        items.push(route.item);
    }
    for w in &workloads {
        if let Some(database) = database(w, services, read) {
            items.push(database);
        }
    }
    items.extend(workloads.into_iter().map(|w| w.item));
    items.extend(releases);
    items.extend(jobs);
    items.extend(claims);
    for item in &mut items {
        if item.name.chars().count() > MAX_NAME {
            item.name = cut(&item.name, MAX_NAME);
        }
        fit(item);
    }
    items
}

/// The `database` item of a workload that runs a database or a cache (the same shape the node
/// refiner reports): engine, class, version, the default port, and how far it is reachable.
fn database(workload: &Workload, services: &[Service], read: &ServicesRead) -> Option<Item> {
    let role = workload.item.role.as_ref()?;
    if role.class != class::DATABASE && role.class != class::CACHE {
        return None;
    }
    let product = role.product.as_deref()?;
    let port = SIGNATURES
        .iter()
        .find(|row| row.product == product)
        .and_then(|row| row.port);
    let mut item = Item::new(
        kinds::DATABASE,
        &format!("{product}/{}", workload.item.key),
        workload.item.name.clone(),
    )
    .in_state(workload.item.state)
    .attr("engine", product)
    .attr("class", role.class.clone())
    .attr("runs_as", WORKLOAD)
    .attr("namespace", workload.namespace.as_str())
    .attr(EXPOSURE, exposure(workload, services, read).as_str())
    .attr("port", port)
    .link(rel::OWNED_BY, workload.item.key.clone());
    if let Some(version) = &role.version {
        item = item.attr("version", version.clone());
    }
    if unread(workload, services, read) {
        item.note(Note::new(exposure::UNREAD, Level::Info));
    }
    item.managed = workload.item.managed;
    item.role = Some(role.clone());
    item.probe.clone_from(&workload.item.probe);
    "databases".clone_into(&mut item.refined_by);
    Some(item)
}

/// An item's key back into `(item kind, namespace, object kind, name)`: the object kind is
/// empty for the item kinds whose key has none (`k8s.job:<namespace>/<name>`).
pub(crate) fn parse_key(key: &str) -> Option<(&str, &str, &str, &str)> {
    let (kind, native) = key.split_once(':')?;
    let mut parts = native.splitn(3, '/');
    let namespace = parts.next()?;
    let second = parts.next()?;
    match parts.next() {
        Some(name) => Some((kind, namespace, second, name)),
        None => Some((kind, namespace, "", second)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{MAX_ATTRS, ServicesRead, assemble, ingress, parse_key, templated};

    #[test]
    fn a_huge_object_is_trimmed_never_the_whole_scan_refused() {
        let paths: Vec<_> = (0..200)
            .map(|i| json!({ "path": format!("/{}{i}", "p".repeat(290)),
                             "backend": { "service": { "name": format!("svc-{i}"), "port": { "number": 80 } } } }))
            .collect();
        let long = "n".repeat(253);
        let object = json!({
            "metadata": { "namespace": "shop", "name": long },
            "spec": { "rules": [{ "host": "h".repeat(300), "http": { "paths": paths } }] }
        });
        let route = ingress(&object).unwrap();
        let items = assemble(
            Vec::new(),
            Vec::new(),
            vec![route],
            &[],
            &ServicesRead::Cluster,
            Vec::new(),
            Vec::new(),
        );
        let item = &items[0];
        assert!(serde_json::to_vec(&item.attrs).unwrap().len() <= MAX_ATTRS);
        assert_eq!(item.attrs["trimmed"], json!(["paths"]));
        assert_eq!(item.name.chars().count(), 200);
        // The control: what fits stays.
        assert_eq!(item.attrs["namespace"], "shop");
        let inventory =
            ever_one_discovery_api::Inventory::assemble(0, 0, Vec::new(), items).validate();
        assert!(inventory.is_ok(), "{inventory:?}");
    }

    #[test]
    fn a_templated_claim_is_template_set_ordinal() {
        assert!(templated("data-pg-0", "data", "pg"));
        assert!(templated("data-pg-12", "data", "pg"));
        assert!(!templated("data-pg-x", "data", "pg"));
        assert!(!templated("data-pg", "data", "pg"));
        assert!(!templated("data-pgadmin-0", "data", "pg"));
    }

    #[test]
    fn a_key_reads_back_into_its_parts() {
        assert_eq!(
            parse_key("k8s.workload:shop/Deployment/web"),
            Some(("k8s.workload", "shop", "Deployment", "web"))
        );
        assert_eq!(
            parse_key("k8s.job:shop/nightly"),
            Some(("k8s.job", "shop", "", "nightly"))
        );
        assert_eq!(parse_key("k8s.job"), None);
    }
}
