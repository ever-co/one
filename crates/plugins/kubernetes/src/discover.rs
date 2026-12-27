//! Discovery (spec 028 / H07 decision 8): what an attached cluster offers, read through the API
//! server, and the capability document computed from it.
//!
//! Bounded on purpose: nodes, API groups and a handful of cluster-scoped class lists, never a
//! cluster-wide list of pods or secrets (constitution V). An optional list the credential may
//! not read is skipped and named in [`Facts::unreadable`].

use std::collections::BTreeSet;

use ever_one_deploy_api::workload_target::{Capabilities, Protocols, VolumeSupport};
use ever_one_k8s_apply::{Client, KubeError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The most nodes read (a larger cluster is reported as cut).
const MAX_NODES: usize = 5_000;
/// The most items of any class list read.
const MAX_CLASSES: usize = 500;

/// The operators Ever One uses where they run (decision 19), by the API group they serve.
const OPERATORS: &[(&str, &str)] = &[
    ("cert-manager.io", "cert-manager"),
    ("postgresql.cnpg.io", "cloudnative-pg"),
    ("external-secrets.io", "external-secrets"),
    ("monitoring.coreos.com", "prometheus-operator"),
    ("snapshot.storage.k8s.io", "volume-snapshots"),
    ("gateway.networking.k8s.io", "gateway-api"),
];

/// The taints that keep workloads off a control-plane node (decision 9, Q-H07-7).
const CONTROL_PLANE_TAINTS: &[&str] = &[
    "node-role.kubernetes.io/control-plane",
    "node-role.kubernetes.io/master",
];

/// One node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Node {
    pub(crate) name: String,
    pub(crate) uid: String,
    pub(crate) ready: bool,
    /// `x86_64` or `arm64` (as the platform names them), else the node's own word.
    pub(crate) arch: String,
    pub(crate) cpu_millis: u64,
    pub(crate) memory_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) region: Option<String>,
    /// Ready, and no control-plane taint keeps workloads off it.
    pub(crate) managed: bool,
    #[serde(default)]
    pub(crate) dual_stack: bool,
}

/// A storage class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StorageClass {
    pub(crate) name: String,
    pub(crate) provisioner: String,
    pub(crate) default: bool,
    pub(crate) expansion: bool,
}

/// What discovery found.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct Facts {
    /// `1.36.4`.
    pub(crate) version: String,
    pub(crate) minor: u32,
    pub(crate) nodes: Vec<Node>,
    #[serde(default)]
    pub(crate) nodes_cut: bool,
    /// Every API group the cluster serves.
    pub(crate) groups: Vec<String>,
    pub(crate) storage_classes: Vec<StorageClass>,
    pub(crate) ingress_classes: Vec<String>,
    pub(crate) gateway_classes: Vec<String>,
    pub(crate) runtime_classes: Vec<String>,
    pub(crate) snapshot_classes: Vec<String>,
    pub(crate) cluster_issuers: Vec<String>,
    pub(crate) operators: Vec<String>,
    pub(crate) load_balancer: bool,
    /// Each ingress class's controller (`k8s.io/ingress-nginx`, …).
    #[serde(default)]
    pub(crate) ingress_controllers: std::collections::BTreeMap<String, String>,
    /// The ingress class marked as the cluster's default.
    #[serde(default)]
    pub(crate) default_ingress_class: Option<String>,
    /// Lists the credential may not read.
    #[serde(default)]
    pub(crate) unreadable: Vec<String>,
}

impl Facts {
    /// Ready nodes.
    pub(crate) fn nodes_ready(&self) -> usize {
        self.nodes.iter().filter(|n| n.ready).count()
    }

    /// Whether the cluster serves `group`.
    pub(crate) fn has_group(&self, group: &str) -> bool {
        self.groups.iter().any(|g| g == group)
    }

    /// The routes API to use (Q-H07-10): Gateway API when a gateway class exists **and** a
    /// Gateway is named for routes to attach to, else Ingress when an ingress class exists, else
    /// none. A cluster's own setting wins, as far as the cluster can follow it.
    pub(crate) fn route_api(&self, setting: Option<&str>, gateway: Option<&str>) -> &'static str {
        let gateway_ok = gateway.is_some_and(|g| g.split_once('/').is_some());
        let ingress_ok = !self.ingress_classes.is_empty();
        match setting {
            Some("none") => "none",
            Some("gateway") if gateway_ok => "gateway",
            Some("ingress") if ingress_ok => "ingress",
            _ if gateway_ok && !self.gateway_classes.is_empty() => "gateway",
            _ if ingress_ok => "ingress",
            _ => "none",
        }
    }

    /// The route API as the render takes it.
    pub(crate) fn routes(
        &self,
        setting: Option<&str>,
        gateway: Option<&str>,
        ingress_class: Option<&str>,
    ) -> ever_one_k8s_render::routes::RouteApi {
        use ever_one_k8s_render::routes::RouteApi;
        match self.route_api(setting, gateway) {
            "gateway" => match gateway.and_then(|g| g.split_once('/')) {
                Some((namespace, name)) => RouteApi::Gateway {
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                },
                None => RouteApi::None,
            },
            "ingress" => {
                let class = ingress_class
                    .map(str::to_owned)
                    .or_else(|| self.default_ingress_class.clone())
                    .or_else(|| {
                        (self.ingress_classes.len() == 1).then(|| self.ingress_classes[0].clone())
                    });
                let nginx = class
                    .as_ref()
                    .and_then(|c| self.ingress_controllers.get(c))
                    .is_some_and(|c| c == "k8s.io/ingress-nginx");
                RouteApi::Ingress { class, nginx }
            }
            _ => RouteApi::None,
        }
    }
}

/// `1.36.4` and its minor from a `/version` answer (`v1.36.4`, `v1.36.4+k3s1`, minor `36+`).
pub(crate) fn version_of(answer: &Value) -> Option<(String, u32)> {
    let git = answer["gitVersion"].as_str()?;
    let version = git.trim_start_matches('v');
    let version = version
        .split(['+', '-'])
        .next()
        .unwrap_or(version)
        .to_owned();
    let minor = answer["minor"]
        .as_str()
        .map(|m| m.trim_end_matches('+').to_owned())
        .and_then(|m| m.parse().ok())
        .or_else(|| version.split('.').nth(1).and_then(|m| m.parse().ok()))?;
    Some((version, minor))
}

/// CPU in thousandths of a core from a quantity (`4`, `3900m`, `0.5`).
pub(crate) fn cpu_millis(quantity: &str) -> u64 {
    if let Some(m) = quantity.strip_suffix('m') {
        return m.parse().unwrap_or(0);
    }
    quantity
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or(0, |v| {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a non-negative, finite core count times 1000"
            )]
            let millis = (v * 1000.0).round() as u64;
            millis
        })
}

/// Memory in MiB from a quantity (`16318240Ki`, `2Gi`, `512M`, plain bytes).
pub(crate) fn memory_mib(quantity: &str) -> u64 {
    const UNITS: &[(&str, u64)] = &[
        ("Ki", 1 << 10),
        ("Mi", 1 << 20),
        ("Gi", 1 << 30),
        ("Ti", 1 << 40),
        ("K", 1_000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
        ("T", 1_000_000_000_000),
    ];
    let (number, factor) = UNITS
        .iter()
        .find_map(|(suffix, f)| quantity.strip_suffix(suffix).map(|n| (n, *f)))
        .unwrap_or((quantity, 1));
    number
        .parse::<u64>()
        .map_or(0, |n| n.saturating_mul(factor) / (1 << 20))
}

fn arch(word: &str) -> String {
    match word {
        "amd64" | "x86_64" => "x86_64".to_owned(),
        "arm64" | "aarch64" => "arm64".to_owned(),
        other => other.to_owned(),
    }
}

fn node(item: &Value) -> Node {
    let labels = &item["metadata"]["labels"];
    let ready = item["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["type"] == "Ready" && c["status"] == "True");
    let kept_off = item["spec"]["taints"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|t| {
            t["effect"] == "NoSchedule"
                && t["key"]
                    .as_str()
                    .is_some_and(|k| CONTROL_PLANE_TAINTS.contains(&k))
        });
    let label = |key: &str| labels[key].as_str().map(str::to_owned);
    Node {
        name: item["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        uid: item["metadata"]["uid"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        ready,
        arch: arch(
            item["status"]["nodeInfo"]["architecture"]
                .as_str()
                .unwrap_or_default(),
        ),
        cpu_millis: cpu_millis(item["status"]["allocatable"]["cpu"].as_str().unwrap_or("0")),
        memory_mib: memory_mib(
            item["status"]["allocatable"]["memory"]
                .as_str()
                .unwrap_or("0"),
        ),
        zone: label("topology.kubernetes.io/zone"),
        region: label("topology.kubernetes.io/region"),
        managed: ready && !kept_off,
        dual_stack: item["spec"]["podCIDRs"]
            .as_array()
            .is_some_and(|c| c.len() >= 2),
    }
}

fn names(items: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = items
        .iter()
        .filter_map(|i| i["metadata"]["name"].as_str().map(str::to_owned))
        .collect();
    out.sort();
    out
}

/// Reads an optional list: a list the credential may not read is skipped and named.
async fn optional_list(
    client: &Client,
    path: &str,
    unreadable: &mut Vec<String>,
) -> Result<Vec<Value>, KubeError> {
    match client.list(path, "", MAX_CLASSES).await {
        Ok(listed) => Ok(listed.items),
        Err(KubeError::Status { status, .. }) if status.as_u16() == 403 => {
            unreadable.push(path.to_owned());
            Ok(Vec::new())
        }
        Err(e) => Err(e),
    }
}

/// The API groups the cluster serves (what validation needs to know which optional rules to
/// ask for).
///
/// # Errors
/// The API server was not reached, or refused the read.
pub(crate) async fn groups(client: &Client) -> Result<Vec<String>, KubeError> {
    let doc = client.get("/apis").await?.unwrap_or(Value::Null);
    let mut groups: Vec<String> = doc["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| g["name"].as_str().map(str::to_owned))
        .collect();
    groups.sort();
    groups.dedup();
    Ok(groups)
}

/// The class lists of a cluster: names only.
struct Classes {
    ingress: Vec<String>,
    gateway: Vec<String>,
    runtime: Vec<String>,
    snapshot: Vec<String>,
    issuers: Vec<String>,
}

/// Reads the class lists; an add-on's list only when the cluster serves its group.
async fn classes(
    client: &Client,
    groups: &[String],
    unreadable: &mut Vec<String>,
) -> Result<Classes, KubeError> {
    let has = |g: &str| groups.iter().any(|x| x == g);
    let mut read = async |path: &str, wanted: bool| -> Result<Vec<String>, KubeError> {
        if wanted {
            Ok(names(&optional_list(client, path, unreadable).await?))
        } else {
            Ok(Vec::new())
        }
    };
    Ok(Classes {
        ingress: read("/apis/networking.k8s.io/v1/ingressclasses", true).await?,
        runtime: read("/apis/node.k8s.io/v1/runtimeclasses", true).await?,
        gateway: read(
            "/apis/gateway.networking.k8s.io/v1/gatewayclasses",
            has("gateway.networking.k8s.io"),
        )
        .await?,
        snapshot: read(
            "/apis/snapshot.storage.k8s.io/v1/volumesnapshotclasses",
            has("snapshot.storage.k8s.io"),
        )
        .await?,
        issuers: read(
            "/apis/cert-manager.io/v1/clusterissuers",
            has("cert-manager.io"),
        )
        .await?,
    })
}

/// Reads what the cluster offers.
///
/// # Errors
/// The API server was not reached, or refused a read discovery cannot do without (the
/// version, the API groups, the nodes).
pub(crate) async fn discover(client: &Client) -> Result<Facts, KubeError> {
    let version = client.get("/version").await?.unwrap_or(Value::Null);
    let (version, minor) = version_of(&version).unwrap_or_default();
    let groups = groups(client).await?;
    let has = |g: &str| groups.iter().any(|x| x == g);

    let listed = client.list("/api/v1/nodes", "", MAX_NODES).await?;
    let nodes: Vec<Node> = listed.items.iter().map(node).collect();
    let mut unreadable = Vec::new();

    let storage_classes = optional_list(
        client,
        "/apis/storage.k8s.io/v1/storageclasses",
        &mut unreadable,
    )
    .await?
    .iter()
    .map(|i| StorageClass {
        name: i["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        provisioner: i["provisioner"].as_str().unwrap_or_default().to_owned(),
        default: i["metadata"]["annotations"]["storageclass.kubernetes.io/is-default-class"]
            == "true",
        expansion: i["allowVolumeExpansion"] == true,
    })
    .collect();
    let ingress_items = optional_list(
        client,
        "/apis/networking.k8s.io/v1/ingressclasses",
        &mut unreadable,
    )
    .await?;
    let ingress_controllers = ingress_items
        .iter()
        .filter_map(|i| {
            Some((
                i["metadata"]["name"].as_str()?.to_owned(),
                i["spec"]["controller"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ))
        })
        .collect();
    let default_ingress_class = ingress_items
        .iter()
        .find(|i| {
            i["metadata"]["annotations"]["ingressclass.kubernetes.io/is-default-class"] == "true"
        })
        .and_then(|i| i["metadata"]["name"].as_str().map(str::to_owned));
    let classes = classes(client, &groups, &mut unreadable).await?;
    let mut operators: Vec<String> = OPERATORS
        .iter()
        .filter(|(group, _)| has(group))
        .map(|(_, name)| (*name).to_owned())
        .collect();
    operators.sort();
    // A load-balancer implementation: one installed in the cluster (it serves its own group), or
    // nodes a cloud's controller manages (they carry a provider id that is not a local tool's).
    let load_balancer = has("metallb.io")
        || listed.items.iter().any(|n| {
            n["spec"]["providerID"]
                .as_str()
                .is_some_and(|p| !p.is_empty() && !p.starts_with("kind://"))
        });
    Ok(Facts {
        version,
        minor,
        nodes,
        nodes_cut: listed.cut,
        groups,
        storage_classes,
        ingress_classes: classes.ingress,
        gateway_classes: classes.gateway,
        runtime_classes: classes.runtime,
        snapshot_classes: classes.snapshot,
        cluster_issuers: classes.issuers,
        operators,
        load_balancer,
        ingress_controllers,
        default_ingress_class,
        unreadable,
    })
}

/// What the cluster can do, from what discovery found and the validation's probes: the facts
/// keys of decision 8. `volumes` stays `none` (spec H13 claims it). The verbs an adapter serves (`logs`, `exec`, `metrics`, `jobs`, release
/// commands, raw manifests) are not claimed here: the adapter adds them (spec 024 decision 1: what
/// a target cannot do it says twice).
pub(crate) fn capabilities(
    facts: &Facts,
    route_setting: Option<&str>,
    gateway: Option<&str>,
    network_policy_enforced: bool,
) -> Capabilities {
    let managed: Vec<&Node> = facts.nodes.iter().filter(|n| n.managed).collect();
    let arch: BTreeSet<String> = managed.iter().map(|n| n.arch.clone()).collect();
    let regions: BTreeSet<String> = managed.iter().filter_map(|n| n.region.clone()).collect();
    let route_api = facts.route_api(route_setting, gateway);
    let storage: Vec<String> = facts
        .storage_classes
        .iter()
        .map(|c| c.name.clone())
        .collect();
    Capabilities {
        arch: arch.into_iter().collect(),
        protocols: Protocols {
            tcp: true,
            udp: true,
            http: route_api != "none",
        },
        public_ingress: route_api != "none",
        // Mounting a volume is spec H13's (claims, moves, snapshots): until a target holds
        // volumes the base key stays `none`, and the storage classes are reported on their own.
        volumes: VolumeSupport::None,
        kubernetes_version: (!facts.version.is_empty()).then(|| facts.version.clone()),
        regions: regions.into_iter().collect(),
        route_api: Some(route_api.to_owned()),
        storage_classes: storage,
        volume_snapshots: !facts.snapshot_classes.is_empty(),
        volume_expansion: facts
            .storage_classes
            .iter()
            .any(|c| c.default && c.expansion),
        autoscaling: facts.has_group("metrics.k8s.io") && facts.has_group("autoscaling"),
        operators: facts.operators.clone(),
        network_policy_enforced,
        load_balancer: facts.load_balancer,
        dual_stack: !managed.is_empty() && managed.iter().all(|n| n.dual_stack),
        ..Capabilities::default()
    }
}

/// What the cluster has room for: its managed nodes' allocatable CPU and memory.
pub(crate) fn capacity(facts: &Facts) -> Value {
    let managed = facts.nodes.iter().filter(|n| n.managed);
    let (cpu, memory, count) = managed.fold((0u64, 0u64, 0u64), |(c, m, n), node| {
        (c + node.cpu_millis, m + node.memory_mib, n + 1)
    });
    json!({ "nodes": count, "cpu_millis": cpu, "memory_mib": memory })
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload_target::VolumeSupport;
    use ever_one_k8s_apply::Client;
    use ever_one_k8s_apply::testing::FakeApiServer;
    use reqwest::StatusCode;
    use serde_json::{Value, json};

    use super::{capabilities, capacity, cpu_millis, discover, memory_mib, version_of};

    #[test]
    fn quantities_and_versions_read_as_the_api_server_writes_them() {
        assert_eq!(cpu_millis("4"), 4000);
        assert_eq!(cpu_millis("3900m"), 3900);
        assert_eq!(cpu_millis("0.5"), 500);
        assert_eq!(cpu_millis("nonsense"), 0);
        assert_eq!(memory_mib("16318240Ki"), 15935);
        assert_eq!(memory_mib("2Gi"), 2048);
        assert_eq!(memory_mib("512Mi"), 512);
        assert_eq!(memory_mib("1073741824"), 1024);
        assert_eq!(
            version_of(&json!({ "gitVersion": "v1.36.4+k3s1", "minor": "36+" })),
            Some(("1.36.4".to_owned(), 36))
        );
        assert_eq!(
            version_of(&json!({ "gitVersion": "v1.35.0" })),
            Some(("1.35.0".to_owned(), 35))
        );
        assert_eq!(version_of(&json!({})), None);
    }

    /// A cluster with everything discovery reads: two workers, a tainted control plane, the
    /// add-on groups, one class of each kind.
    pub(crate) fn rich_cluster(
        call: &ever_one_k8s_apply::testing::Recorded,
    ) -> Option<(StatusCode, Value)> {
        let list = |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
        let named = |name: &str| json!({ "metadata": { "name": name } });
        let worker = |name: &str, zone: &str| {
            json!({
                "metadata": { "name": name, "uid": format!("uid-{name}"),
                              "labels": { "topology.kubernetes.io/zone": zone,
                                          "topology.kubernetes.io/region": "eu-1" } },
                "spec": { "podCIDRs": ["10.0.0.0/24", "fd00::/64"] },
                "status": { "conditions": [{ "type": "Ready", "status": "True" }],
                            "nodeInfo": { "architecture": "amd64" },
                            "allocatable": { "cpu": "4", "memory": "8Gi" } }
            })
        };
        match call.path.as_str() {
            "/version" => Some((
                StatusCode::OK,
                json!({ "gitVersion": "v1.36.4", "minor": "36" }),
            )),
            "/apis" => Some((
                StatusCode::OK,
                json!({ "groups": [
                    { "name": "apps" }, { "name": "autoscaling" }, { "name": "metrics.k8s.io" },
                    { "name": "gateway.networking.k8s.io" }, { "name": "cert-manager.io" },
                    { "name": "postgresql.cnpg.io" }, { "name": "snapshot.storage.k8s.io" },
                    { "name": "metallb.io" }
                ] }),
            )),
            "/api/v1/nodes" => list(json!([
                worker("w1", "eu-1a"),
                worker("w2", "eu-1b"),
                {
                    "metadata": { "name": "cp", "uid": "uid-cp" },
                    "spec": { "taints": [{ "key": "node-role.kubernetes.io/control-plane", "effect": "NoSchedule" }] },
                    "status": { "conditions": [{ "type": "Ready", "status": "True" }],
                                "nodeInfo": { "architecture": "arm64" },
                                "allocatable": { "cpu": "2", "memory": "4Gi" } }
                }
            ])),
            "/apis/storage.k8s.io/v1/storageclasses" => list(json!([{
                "metadata": { "name": "standard",
                              "annotations": { "storageclass.kubernetes.io/is-default-class": "true" } },
                "provisioner": "csi.example", "allowVolumeExpansion": true
            }])),
            "/apis/networking.k8s.io/v1/ingressclasses" => list(json!([named("nginx")])),
            "/apis/node.k8s.io/v1/runtimeclasses" => list(json!([named("sandboxed")])),
            "/apis/gateway.networking.k8s.io/v1/gatewayclasses" => list(json!([named("gw")])),
            "/apis/snapshot.storage.k8s.io/v1/volumesnapshotclasses" => {
                list(json!([named("snap")]))
            }
            "/apis/cert-manager.io/v1/clusterissuers" => {
                Some((StatusCode::FORBIDDEN, json!({ "kind": "Status" })))
            }
            _ => None,
        }
    }

    /// A fake API server's discovery fills every key of decision 8 that
    /// discovery owns.
    #[tokio::test]
    async fn discovery_of_a_rich_cluster_fills_every_key() {
        let fake = FakeApiServer::new();
        fake.answer_with(rich_cluster);
        let client = Client::new(reqwest::Client::new(), fake.serve().await, "t");
        let facts = discover(&client).await.unwrap();
        assert_eq!((facts.version.as_str(), facts.minor), ("1.36.4", 36));
        assert_eq!(facts.nodes.len(), 3);
        assert_eq!(
            facts.nodes.iter().filter(|n| n.managed).count(),
            2,
            "the tainted control plane is not managed"
        );
        assert_eq!(
            facts.unreadable,
            ["/apis/cert-manager.io/v1/clusterissuers"]
        );

        let caps = capabilities(&facts, None, Some("edge/gw"), true);
        assert_eq!(caps.arch, ["x86_64"], "only managed nodes count");
        assert_eq!(caps.regions, ["eu-1"]);
        assert_eq!(caps.route_api.as_deref(), Some("gateway"));
        assert!(caps.protocols.http && caps.public_ingress);
        assert_eq!(
            caps.volumes,
            VolumeSupport::None,
            "volumes are spec H13's to claim"
        );
        assert_eq!(caps.storage_classes, ["standard"]);
        assert!(caps.volume_snapshots && caps.volume_expansion && caps.autoscaling);
        assert_eq!(
            caps.operators,
            [
                "cert-manager",
                "cloudnative-pg",
                "gateway-api",
                "volume-snapshots"
            ]
        );
        assert!(caps.network_policy_enforced && caps.load_balancer && caps.dual_stack);
        assert_eq!(caps.kubernetes_version.as_deref(), Some("1.36.4"));
        // No verb is claimed by discovery: the adapter claims what it serves.
        assert!(!caps.exec && !caps.logs && !caps.metrics && !caps.jobs);
        assert!(!caps.raw_manifests && !caps.release_commands);
        assert_eq!(
            capacity(&facts),
            json!({ "nodes": 2, "cpu_millis": 8000, "memory_mib": 16384 })
        );
    }

    /// The control: a bare cluster claims none of the keys a rich one does.
    #[tokio::test]
    async fn discovery_of_a_bare_cluster_claims_nothing_it_lacks() {
        let fake = FakeApiServer::new();
        fake.answer_with(|call| match call.path.as_str() {
            "/version" => Some((StatusCode::OK, json!({ "gitVersion": "v1.35.2" }))),
            "/apis" => Some((StatusCode::OK, json!({ "groups": [{ "name": "apps" }] }))),
            _ => Some((StatusCode::OK, json!({ "items": [], "metadata": {} }))),
        });
        let client = Client::new(reqwest::Client::new(), fake.serve().await, "t");
        let facts = discover(&client).await.unwrap();
        let caps = capabilities(&facts, None, None, false);
        assert_eq!(caps.route_api.as_deref(), Some("none"));
        assert!(!caps.protocols.http && !caps.public_ingress);
        assert_eq!(caps.volumes, VolumeSupport::None);
        assert!(
            !caps.volume_snapshots && !caps.autoscaling && !caps.load_balancer && !caps.dual_stack
        );
        assert!(caps.operators.is_empty() && caps.arch.is_empty());
        // A setting is followed only as far as the cluster can: no ingress class, no Ingress.
        assert_eq!(
            capabilities(&facts, Some("ingress"), None, false)
                .route_api
                .as_deref(),
            Some("none")
        );
        // The control: with a class, the setting is followed, and a Gateway needs its name.
        let mut classes = facts.clone();
        classes.ingress_classes = vec!["traefik".into()];
        classes.gateway_classes = vec!["edge".into()];
        assert_eq!(
            classes.route_api(Some("ingress"), Some("edge/gw")),
            "ingress"
        );
        assert_eq!(classes.route_api(None, None), "ingress", "no named Gateway");
        assert_eq!(classes.route_api(None, Some("edge/gw")), "gateway");
        assert_eq!(classes.route_api(Some("none"), Some("edge/gw")), "none");
        let fetched: Vec<String> = fake.take().into_iter().map(|c| c.path).collect();
        assert!(
            !fetched
                .iter()
                .any(|p| p.contains("gatewayclasses") || p.contains("clusterissuers")),
            "an add-on's list is read only when the cluster serves its group: {fetched:?}"
        );
        assert!(
            !fetched
                .iter()
                .any(|p| p.ends_with("/pods") || p.ends_with("/secrets")),
            "discovery never lists pods or secrets"
        );
    }
}
