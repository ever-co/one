//! The objects every managed namespace gets (spec 028 / H07 decision 12): a default-deny
//! `NetworkPolicy` with the allowances workloads need and a second one for the helpers only their
//! app reaches ([`network_policies`]), a `LimitRange` with defaults, and a `ResourceQuota` sized
//! from what the namespace's workloads may run at once ([`quota_totals`], [`resource_quota`]).
//!
//! In-cluster traffic is allowed by **selectors** (the same namespace, the DNS pods, the route
//! controller's namespace), never by a guessed pod address range; the internet is allowed by
//! address ranges with every private, link-local, shared and loopback range cut out.
//!
//! These objects belong to the namespace, not to one resource: they carry
//! `one.ever.co/scope=namespace`, and removing one resource never removes them.

use serde_json::{Value, json};

use crate::names::{self, label};

/// The label that marks an object as the namespace's own.
pub const SCOPE: &str = "one.ever.co/scope";

/// The name of the namespace's network policy.
pub const NETWORK_POLICY: &str = "ever-one-default";
/// The name of the namespace's network policy for the helpers only their app reaches. No
/// workload's own policy is named so: those end in `-reach` or `-operator`.
pub const REACH_NETWORK_POLICY: &str = "ever-one-reach-default";
/// The name of the namespace's limit range.
pub const LIMIT_RANGE: &str = "ever-one-default";
/// The name of the namespace's resource quota.
pub const RESOURCE_QUOTA: &str = "ever-one-default";

/// The `LimitRange`'s default limit for a container that names none: 1 CPU, 1 GiB.
const DEFAULT_LIMIT_MILLIS: u64 = 1000;
const DEFAULT_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

/// The IPv4 ranges a workload's internet egress never reaches.
const NOT_INTERNET_V4: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
    "127.0.0.0/8",
];
/// The IPv6 ranges a workload's internet egress never reaches.
const NOT_INTERNET_V6: &[&str] = &["fc00::/7", "fe80::/10", "::1/128"];

fn metadata(name: &str, namespace: &str) -> Value {
    json!({
        "name": name,
        "namespace": namespace,
        "labels": { label::MANAGED_BY: names::MANAGED_BY, SCOPE: "namespace" },
    })
}

/// The network policies of a managed namespace, in the order they are written. Together they
/// select every pod of it: [`reach_network_policy`] the helpers only their app reaches,
/// [`network_policy`] every other one. Both are there whatever runs in the namespace.
#[must_use]
pub fn network_policies(
    namespace: &str,
    ingress_namespaces: &[String],
    egress_allow: &[String],
) -> [Value; 2] {
    [
        reach_network_policy(namespace, egress_allow),
        network_policy(namespace, ingress_namespaces, egress_allow),
    ]
}

/// The namespace's policy for the helpers only their app reaches (`one.ever.co/reach`, spec 089 /
/// H68 decision 12): nothing comes in, and they are let out as every other pod is.
///
/// Policies add up, so a workload's own policy ([`crate::standard::reach_policy`]) still lets the
/// app in. That one goes with the workload's last helper, while a pod it held may still run; a pod
/// no policy selects is open to the whole cluster, and this one keeps selecting it.
#[must_use]
pub fn reach_network_policy(namespace: &str, egress_allow: &[String]) -> Value {
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": metadata(REACH_NETWORK_POLICY, namespace),
        "spec": {
            "podSelector": {
                "matchExpressions": [{ "key": label::REACH, "operator": "Exists" }],
            },
            "policyTypes": ["Ingress", "Egress"],
            "egress": egress_rules(egress_allow),
        },
    })
}

/// Default deny, then: ingress from the same namespace and from `ingress_namespaces` (the route
/// controller's); egress to the cluster's DNS, the same namespace, `egress_allow` (address
/// ranges a cluster's owner names) and the internet.
///
/// It selects every pod but a helper only its app reaches (`one.ever.co/reach`, spec 089 / H68
/// decision 12), which [`reach_network_policy`] and its workload's own policy hold
/// ([`crate::standard::reach_policy`]): in a namespace without such a pod it selects exactly the
/// pods it always did.
#[must_use]
pub fn network_policy(
    namespace: &str,
    ingress_namespaces: &[String],
    egress_allow: &[String],
) -> Value {
    let mut from = vec![json!({ "podSelector": {} })];
    for ns in ingress_namespaces {
        from.push(json!({ "namespaceSelector": { "matchLabels": { "kubernetes.io/metadata.name": ns } } }));
    }
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": metadata(NETWORK_POLICY, namespace),
        "spec": {
            "podSelector": {
                "matchExpressions": [{ "key": label::REACH, "operator": "DoesNotExist" }],
            },
            "policyTypes": ["Ingress", "Egress"],
            "ingress": [{ "from": from }],
            "egress": egress_rules(egress_allow),
        },
    })
}

/// What every managed pod may reach: the cluster's DNS, the same namespace, the internet with
/// every private range cut out, and `egress_allow`.
#[must_use]
pub fn egress_rules(egress_allow: &[String]) -> Vec<Value> {
    let mut egress = vec![
        json!({
            "to": [{ "namespaceSelector": { "matchLabels": { "kubernetes.io/metadata.name": "kube-system" } },
                     "podSelector": { "matchLabels": { "k8s-app": "kube-dns" } } }],
            "ports": [{ "protocol": "UDP", "port": 53 }, { "protocol": "TCP", "port": 53 }],
        }),
        json!({ "to": [{ "podSelector": {} }] }),
        json!({ "to": [
            { "ipBlock": { "cidr": "0.0.0.0/0", "except": NOT_INTERNET_V4 } },
            { "ipBlock": { "cidr": "::/0", "except": NOT_INTERNET_V6 } },
        ] }),
    ];
    if !egress_allow.is_empty() {
        egress.push(json!({ "to": egress_allow.iter().map(|c| json!({ "ipBlock": { "cidr": c } })).collect::<Vec<_>>() }));
    }
    egress
}

/// The policy of an operator's instances (spec 035 / H14, H07), added to the namespace's default
/// one (policies add up): ingress from the operator's namespace on its instance port, and egress to
/// the API server's addresses (`api`, each `(address, port)`), which the default policy denies with
/// every other private address. It selects only the resource's own pods.
#[must_use]
pub fn operator_policy(
    name: &str,
    namespace: &str,
    selector: &std::collections::BTreeMap<String, String>,
    operator_namespace: &str,
    instance_port: u16,
    api: &[(String, u16)],
) -> Value {
    let to: Vec<Value> = api
        .iter()
        .map(|(address, _)| {
            let cidr = if address.contains(':') {
                format!("{address}/128")
            } else {
                format!("{address}/32")
            };
            json!({ "ipBlock": { "cidr": cidr } })
        })
        .collect();
    let mut ports: Vec<u16> = api.iter().map(|(_, port)| *port).collect();
    ports.sort_unstable();
    ports.dedup();
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": metadata(name, namespace),
        "spec": {
            "podSelector": { "matchLabels": selector },
            "policyTypes": ["Ingress", "Egress"],
            "ingress": [{
                "from": [{ "namespaceSelector": { "matchLabels": {
                    "kubernetes.io/metadata.name": operator_namespace } } }],
                "ports": [{ "protocol": "TCP", "port": instance_port }],
            }],
            "egress": [{
                "to": to,
                "ports": ports.iter().map(|p| json!({ "protocol": "TCP", "port": p })).collect::<Vec<_>>(),
            }],
        },
    })
}

/// Defaults for a container that names no size: 100m and 128 MiB requested, 1 CPU and 1 GiB at
/// most (decision 12).
#[must_use]
pub fn limit_range(namespace: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "LimitRange",
        "metadata": metadata(LIMIT_RANGE, namespace),
        "spec": { "limits": [{
            "type": "Container",
            "defaultRequest": { "cpu": "100m", "memory": "128Mi" },
            "default": { "cpu": "1", "memory": "1Gi" },
        }] },
    })
}

/// What a namespace may run at once (decision 12), before the quota's headroom.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QuotaTotals {
    /// The CPU limits of every pod that may run at once, in thousandths of a core.
    pub cpu_millis: u64,
    /// Their memory limits, in bytes.
    pub memory_bytes: u64,
    /// The pods.
    pub pods: u64,
    /// The persistent volume claims there are.
    pub claims: u64,
    /// The storage they request, in bytes.
    pub storage_bytes: u64,
}

impl QuotaTotals {
    /// Adds `more` to these totals.
    pub fn add(&mut self, more: &Self) {
        self.cpu_millis += more.cpu_millis;
        self.memory_bytes += more.memory_bytes;
        self.pods += more.pods;
        self.claims += more.claims;
        self.storage_bytes += more.storage_bytes;
    }
}

/// CPU in thousandths of a core from a quantity (`250m`, `1`, `0.5`); `None` when it is not one.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "checked finite and not negative first; a quota is far below u64::MAX"
)]
fn cpu_millis(quantity: &str) -> Option<u64> {
    let millis = match quantity.strip_suffix('m') {
        Some(n) => n.parse::<f64>().ok()?,
        None => quantity.parse::<f64>().ok()? * 1000.0,
    };
    (millis.is_finite() && millis >= 0.0).then(|| millis.ceil() as u64)
}

/// Bytes from a quantity (`128Mi`, `1Gi`, `500M`, `1000`); `None` when it is not one.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "checked finite and not negative first; a quota is far below u64::MAX"
)]
fn bytes(quantity: &str) -> Option<u64> {
    const SUFFIXES: &[(&str, f64)] = &[
        ("Ki", 1024.0),
        ("Mi", 1_048_576.0),
        ("Gi", 1_073_741_824.0),
        ("Ti", 1_099_511_627_776.0),
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
    ];
    let (number, scale) = SUFFIXES
        .iter()
        .find_map(|(suffix, scale)| quantity.strip_suffix(suffix).map(|n| (n, *scale)))
        .unwrap_or((quantity, 1.0));
    let value = number.parse::<f64>().ok()? * scale;
    (value.is_finite() && value >= 0.0).then(|| value.ceil() as u64)
}

/// One container's limits, the `LimitRange`'s defaults for what it does not name.
fn container_limits(container: &Value) -> (u64, u64) {
    let limits = &container["resources"]["limits"];
    (
        limits["cpu"]
            .as_str()
            .and_then(cpu_millis)
            .unwrap_or(DEFAULT_LIMIT_MILLIS),
        limits["memory"]
            .as_str()
            .and_then(bytes)
            .unwrap_or(DEFAULT_LIMIT_BYTES),
    )
}

/// A pod's limits as the quota counts them: its containers together, or its largest init
/// container when that is more.
fn pod_limits(spec: &Value) -> (u64, u64) {
    let all = |list: &Value| -> Vec<(u64, u64)> {
        list.as_array()
            .into_iter()
            .flatten()
            .map(container_limits)
            .collect()
    };
    let containers = all(&spec["containers"]);
    let init = all(&spec["initContainers"]);
    let cpu: u64 = containers.iter().map(|(c, _)| c).sum();
    let memory: u64 = containers.iter().map(|(_, m)| m).sum();
    let init_cpu = init.iter().map(|(c, _)| *c).max().unwrap_or(0);
    let init_memory = init.iter().map(|(_, m)| *m).max().unwrap_or(0);
    (cpu.max(init_cpu), memory.max(init_memory))
}

/// The most replicas of `deployment` that may run: its autoscaler's maximum when one of
/// `autoscalers` scales it, else its replica count.
fn most_replicas(deployment: &Value, autoscalers: &[Value]) -> u64 {
    let name = deployment["metadata"]["name"].as_str();
    autoscalers
        .iter()
        .find(|a| {
            a["spec"]["scaleTargetRef"]["kind"] == "Deployment"
                && a["spec"]["scaleTargetRef"]["name"].as_str() == name
        })
        .and_then(|a| a["spec"]["maxReplicas"].as_u64())
        .unwrap_or_else(|| deployment["spec"]["replicas"].as_u64().unwrap_or(1))
}

/// What `deployments` may run at once (decision 12): each one's pod limits times its most
/// replicas plus the one pod a rolling update adds, with `autoscalers`' maxima; and the `claims`
/// there are with the storage they request. A container that names no limit counts at the
/// `LimitRange`'s default.
#[must_use]
pub fn quota_totals(deployments: &[Value], autoscalers: &[Value], claims: &[Value]) -> QuotaTotals {
    let mut totals = QuotaTotals::default();
    for d in deployments {
        let pods = most_replicas(d, autoscalers) + 1;
        let (cpu, memory) = pod_limits(&d["spec"]["template"]["spec"]);
        totals.pods += pods;
        totals.cpu_millis += cpu * pods;
        totals.memory_bytes += memory * pods;
    }
    totals.claims = claims.len() as u64;
    totals.storage_bytes = claims
        .iter()
        .filter_map(|c| c["spec"]["resources"]["requests"]["storage"].as_str())
        .filter_map(bytes)
        .sum();
    totals
}

/// The API group of `CloudNativePG`'s kinds.
const CNPG_GROUP: &str = "postgresql.cnpg.io/";

/// The label `CloudNativePG` puts on its claims and pods: the `Cluster` they belong to.
pub const CNPG_CLUSTER_LABEL: &str = "cnpg.io/cluster";

/// The `CloudNativePG` `Cluster`s among `objects`, by name.
#[must_use]
pub fn operator_clusters(objects: &[Value]) -> Vec<&Value> {
    objects
        .iter()
        .filter(|o| {
            o["kind"] == "Cluster"
                && o["apiVersion"]
                    .as_str()
                    .is_some_and(|v| v.starts_with(CNPG_GROUP))
        })
        .collect()
}

/// Whether `claim` belongs to one of `clusters` (its operator labels it): counted as the
/// `Cluster`'s own storage, not again as a claim that is there (spec 035 / H14).
#[must_use]
pub fn of_operator_cluster(claim: &Value, clusters: &[&Value]) -> bool {
    claim["metadata"]["labels"][CNPG_CLUSTER_LABEL]
        .as_str()
        .is_some_and(|name| {
            clusters
                .iter()
                .any(|c| c["metadata"]["name"].as_str() == Some(name))
        })
}

/// What the operator's `clusters` ask of a namespace's quota (spec 035 / H14): each `Cluster`'s
/// instances, and one pod more for the operator's bootstrap or join Job, at the limits it names;
/// one claim per instance of its storage, and another of its WAL storage when it has one.
#[must_use]
pub fn operator_totals(clusters: &[&Value]) -> QuotaTotals {
    let mut totals = QuotaTotals::default();
    for cluster in clusters {
        let spec = &cluster["spec"];
        let instances = spec["instances"].as_u64().unwrap_or(1).max(1);
        let pods = instances + 1;
        let limits = &spec["resources"]["limits"];
        let cpu = limits["cpu"]
            .as_str()
            .and_then(cpu_millis)
            .unwrap_or(DEFAULT_LIMIT_MILLIS);
        let memory = limits["memory"]
            .as_str()
            .and_then(bytes)
            .unwrap_or(DEFAULT_LIMIT_BYTES);
        totals.pods += pods;
        totals.cpu_millis += cpu * pods;
        totals.memory_bytes += memory * pods;
        for storage in [&spec["storage"], &spec["walStorage"]] {
            if let Some(size) = storage["size"].as_str().and_then(bytes) {
                totals.claims += instances;
                totals.storage_bytes += size * instances;
            }
        }
    }
    totals
}

/// What `quota` (a `ResourceQuota` with its `status.used`) cannot give of `needs`, one line per
/// resource it limits: `requests.storage` and `persistentvolumeclaims`, `pods`, and CPU and
/// memory, as limits or as requests (an operator's pods request what they limit). Empty when it
/// gives it all, or limits none of these.
#[must_use]
pub fn quota_shortfall(quota: &Value, needs: &QuotaTotals) -> Vec<String> {
    let hard = &quota["spec"]["hard"];
    let used = &quota["status"]["used"];
    let mut out = Vec::new();
    let mut check =
        |key: &str, need: u64, read: fn(&str) -> Option<u64>, show: fn(u64) -> String| {
            let Some(limit) = hard[key].as_str().and_then(read) else {
                return;
            };
            let taken = used[key].as_str().and_then(read).unwrap_or(0);
            let left = limit.saturating_sub(taken);
            if need > left {
                out.push(format!(
                    "`{key}`: {} left, {} needed",
                    show(left),
                    show(need)
                ));
            }
        };
    let count = |q: &str| q.parse::<u64>().ok();
    let plain = |n: u64| n.to_string();
    let mebibytes = |n: u64| format!("{}Mi", n.div_ceil(MIB));
    let millicores = |n: u64| format!("{n}m");
    check("requests.storage", needs.storage_bytes, bytes, mebibytes);
    check("persistentvolumeclaims", needs.claims, count, plain);
    check("pods", needs.pods, count, plain);
    for key in ["limits.cpu", "requests.cpu", "cpu"] {
        check(key, needs.cpu_millis, cpu_millis, millicores);
    }
    for key in ["limits.memory", "requests.memory", "memory"] {
        check(key, needs.memory_bytes, bytes, mebibytes);
    }
    out
}

/// The namespace's `ResourceQuota` (decision 12): CPU and memory limits and pods with a fifth
/// more than `totals` (rounded up), the claims and storage there are, and no `LoadBalancer` or
/// `NodePort` Service (Ever One renders neither). `compute` is false when the namespace has no
/// `LimitRange`: a quota on limits would then refuse every container that names none, so only
/// the counts are kept.
#[must_use]
pub fn resource_quota(namespace: &str, totals: &QuotaTotals, compute: bool) -> Value {
    let headroom = |n: u64| n + n.div_ceil(5);
    let mut hard = serde_json::Map::new();
    if compute {
        hard.insert(
            "limits.cpu".into(),
            json!(format!("{}m", headroom(totals.cpu_millis))),
        );
        hard.insert(
            "limits.memory".into(),
            json!(format!("{}Mi", headroom(totals.memory_bytes).div_ceil(MIB))),
        );
    }
    hard.insert("pods".into(), json!(headroom(totals.pods).to_string()));
    hard.insert(
        "persistentvolumeclaims".into(),
        json!(totals.claims.to_string()),
    );
    hard.insert(
        "requests.storage".into(),
        json!(format!("{}Mi", totals.storage_bytes.div_ceil(MIB))),
    );
    hard.insert("services.loadbalancers".into(), json!("0"));
    hard.insert("services.nodeports".into(), json!("0"));
    json!({
        "apiVersion": "v1",
        "kind": "ResourceQuota",
        "metadata": metadata(RESOURCE_QUOTA, namespace),
        "spec": { "hard": hard },
    })
}

#[cfg(test)]
mod tests {
    use super::{
        QuotaTotals, limit_range, network_policies, network_policy, quota_totals, resource_quota,
    };
    use crate::objects::Object;

    /// Spec 089 / H68 decision 12: a namespace has the policy of the helpers only their app
    /// reaches whether or not it holds one. It is the namespace's own object (no resource's label,
    /// so no resource's prune finds it), lets nothing in, and lets out what the default one does.
    #[test]
    fn a_namespace_always_has_a_policy_for_helpers_only_their_app_reaches() {
        let allowed = ["203.0.113.0/24".to_owned()];
        let [reach, default] = network_policies("shop", &["ingress-nginx".to_owned()], &allowed);
        assert_eq!(
            default,
            network_policy("shop", &["ingress-nginx".to_owned()], &allowed)
        );
        assert_eq!(
            reach["metadata"],
            serde_json::json!({
                "name": "ever-one-reach-default",
                "namespace": "shop",
                "labels": {
                    "app.kubernetes.io/managed-by": "ever-one",
                    "one.ever.co/scope": "namespace",
                },
            })
        );
        assert_eq!(
            reach["spec"]["podSelector"],
            serde_json::json!({ "matchExpressions": [
                { "key": "one.ever.co/reach", "operator": "Exists" }
            ] })
        );
        assert_eq!(
            reach["spec"]["policyTypes"],
            serde_json::json!(["Ingress", "Egress"])
        );
        assert!(reach["spec"].get("ingress").is_none(), "nothing comes in");
        assert_eq!(reach["spec"]["egress"], default["spec"]["egress"]);
        assert!(Object::from_body(reach).is_some(), "a kind of the table");
    }

    #[test]
    fn the_network_policy_denies_by_default_and_allows_by_selector() {
        let np = network_policy(
            "shop",
            &["ingress-nginx".to_owned()],
            &["203.0.113.0/24".to_owned()],
        );
        // Every pod but a helper only its app reaches (spec 089 / H68 decision 12).
        assert_eq!(
            np["spec"]["podSelector"],
            serde_json::json!({ "matchExpressions": [
                { "key": "one.ever.co/reach", "operator": "DoesNotExist" }
            ] })
        );
        assert_eq!(
            np["spec"]["policyTypes"],
            serde_json::json!(["Ingress", "Egress"])
        );
        let from = np["spec"]["ingress"][0]["from"].as_array().unwrap();
        assert_eq!(
            from.len(),
            2,
            "the same namespace and the route controller's"
        );
        let egress = np["spec"]["egress"].as_array().unwrap();
        let text = np.to_string();
        assert!(text.contains("\"10.0.0.0/8\"") && text.contains("\"169.254.0.0/16\""));
        assert!(text.contains("203.0.113.0/24"));
        assert_eq!(egress.len(), 4);
        // No rule names a pod address range of the cluster itself.
        assert!(!text.contains("10.244.") && !text.contains("10.42."));
        assert!(Object::from_body(np).is_some());
        assert!(Object::from_body(limit_range("shop")).is_some());
    }

    /// Decision 12's quota maths: each Deployment's pod limits times its replicas (or its
    /// autoscaler's maximum) plus one; a container without limits counts at the `LimitRange`'s
    /// default; an init container counts when it is the larger; a fifth more as headroom; claims
    /// as they are. Control: without a `LimitRange` the quota keeps only the counts.
    #[test]
    fn the_quota_is_sized_from_what_may_run_at_once() {
        use serde_json::json;

        let deployment = |name: &str, replicas: u64, containers: serde_json::Value| {
            json!({ "metadata": { "name": name },
                    "spec": { "replicas": replicas,
                              "template": { "spec": { "containers": containers } } } })
        };
        let web = deployment(
            "web",
            2,
            json!([{ "resources": { "limits": { "cpu": "500m", "memory": "256Mi" } } }]),
        );
        // No limits: the LimitRange's 1 CPU and 1 GiB.
        let worker = deployment("worker", 1, json!([{}]));
        let mut migrate = deployment(
            "migrate",
            1,
            json!([{ "resources": { "limits": { "cpu": "100m", "memory": "64Mi" } } }]),
        );
        migrate["spec"]["template"]["spec"]["initContainers"] =
            json!([{ "resources": { "limits": { "cpu": "2", "memory": "2Gi" } } }]);
        let hpa = json!({ "spec": { "scaleTargetRef": { "kind": "Deployment", "name": "web" },
                                    "maxReplicas": 5 } });
        let claim = json!({ "spec": { "resources": { "requests": { "storage": "1Gi" } } } });
        let totals = quota_totals(&[web, worker, migrate], &[hpa], &[claim]);
        assert_eq!(
            totals,
            QuotaTotals {
                // web: 500m x 6; worker: 1000m x 2; migrate: its init container's 2000m x 2.
                cpu_millis: 3000 + 2000 + 4000,
                memory_bytes: (256 * 6 + 1024 * 2 + 2048 * 2) * 1024 * 1024,
                pods: 6 + 2 + 2,
                claims: 1,
                storage_bytes: 1024 * 1024 * 1024,
            }
        );
        let quota = resource_quota("shop", &totals, true);
        let hard = &quota["spec"]["hard"];
        assert_eq!(hard["limits.cpu"], "10800m");
        assert_eq!(hard["limits.memory"], "9216Mi");
        assert_eq!(hard["pods"], "12");
        assert_eq!(hard["persistentvolumeclaims"], "1");
        assert_eq!(hard["requests.storage"], "1024Mi");
        assert_eq!(hard["services.loadbalancers"], "0");
        assert_eq!(quota["metadata"]["labels"][super::SCOPE], "namespace");
        assert!(crate::objects::Object::from_body(quota).is_some());

        let counts = resource_quota("shop", &totals, false);
        assert!(counts["spec"]["hard"].get("limits.cpu").is_none());
        assert!(counts["spec"]["hard"].get("limits.memory").is_none());
        assert_eq!(counts["spec"]["hard"]["pods"], "12");
        assert_eq!(
            resource_quota("shop", &QuotaTotals::default(), true)["spec"]["hard"]["pods"],
            "0",
            "an empty namespace runs nothing"
        );
    }
    /// Spec 035 / H14: a `CloudNativePG` `Cluster` asks its instances (and one Job pod) at their
    /// limits and a claim of its storage per instance; a quota that leaves less is short by name,
    /// and one that leaves enough (or limits none of these) is not.
    #[test]
    fn an_operators_cluster_counts_into_the_quota() {
        use serde_json::json;

        use super::{
            QuotaTotals, of_operator_cluster, operator_clusters, operator_totals, quota_shortfall,
        };
        let cluster = json!({ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
            "metadata": { "name": "main" },
            "spec": { "instances": 1, "storage": { "size": "3Gi" },
                      "resources": { "limits": { "cpu": "500m", "memory": "512Mi" } } } });
        let objects = [cluster, json!({ "apiVersion": "v1", "kind": "Secret" })];
        let clusters = operator_clusters(&objects);
        assert_eq!(clusters.len(), 1);
        let needs = operator_totals(&clusters);
        assert_eq!(
            needs,
            QuotaTotals {
                cpu_millis: 1000,
                memory_bytes: 2 * 512 * 1024 * 1024,
                pods: 2,
                claims: 1,
                storage_bytes: 3 * 1024 * 1024 * 1024,
            }
        );
        let own = json!({ "metadata": { "labels": { "cnpg.io/cluster": "main" } } });
        let other = json!({ "metadata": { "labels": { "cnpg.io/cluster": "logs" } } });
        assert!(of_operator_cluster(&own, &clusters) && !of_operator_cluster(&other, &clusters));

        // Just below the storage: short by name.
        let quota = |hard: serde_json::Value, used: serde_json::Value| json!({ "spec": { "hard": hard }, "status": { "used": used } });
        let short = quota_shortfall(
            &quota(
                json!({ "requests.storage": "4Gi" }),
                json!({ "requests.storage": "2Gi" }),
            ),
            &needs,
        );
        assert_eq!(short, ["`requests.storage`: 2048Mi left, 3072Mi needed"]);
        let short = quota_shortfall(
            &quota(
                json!({ "pods": "3", "limits.memory": "2Gi" }),
                json!({ "pods": "2" }),
            ),
            &needs,
        );
        assert_eq!(short.len(), 1, "{short:?}");
        assert!(
            short[0].starts_with("`pods`: 1 left, 2 needed"),
            "{short:?}"
        );
        // The controls: room enough, and a quota that limits none of these.
        assert!(
            quota_shortfall(
                &quota(
                    json!({ "requests.storage": "10Gi", "pods": "10", "limits.cpu": "2" }),
                    json!({})
                ),
                &needs
            )
            .is_empty()
        );
        assert!(
            quota_shortfall(
                &quota(json!({ "services.nodeports": "0" }), json!({})),
                &needs
            )
            .is_empty()
        );
    }
}
