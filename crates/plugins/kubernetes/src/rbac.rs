//! What Ever One needs to be allowed to do in an attached cluster (spec 028 / H07 plan §3), as
//! **one table**. The YAML a person applies ([`yaml`]) and the check that a credential holds it
//! ([`required`], used by validation) are both generated from [`RULES`], so they cannot disagree:
//! a verb the YAML grants is a verb validation asks for, and the reverse.
//!
//! Two roles:
//!
//! - `ever-one-cluster` (a `ClusterRole`, bound cluster-wide): read what discovery reads, manage
//!   namespaces, and bind the second role inside namespaces. Nothing here reads a Secret or a pod.
//! - `ever-one-workloads` (a `ClusterRole`, bound **per managed namespace**): everything a
//!   workload is made of. Ever One binds it to itself in each namespace it creates; with
//!   [`Scope::Namespaces`] a person binds it in the namespaces they prepared, and Ever One holds
//!   no cluster-wide right at all.
//!
//! A rule whose API group belongs to an add-on (Gateway API, cert-manager, External Secrets,
//! `CloudNativePG`, volume snapshots, metrics) is `optional`: validation asks for it only when
//! discovery found the group, and the YAML always grants it (granting a verb on a kind that is
//! not installed is harmless).

use std::fmt::Write as _;

use ever_one_k8s_apply::attached::BUILDS_NAMESPACE;

/// How far the published access reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Both roles: Ever One creates namespaces and binds itself in them.
    Cluster,
    /// The workloads role only, bound by a person in each namespace they prepared.
    Namespaces,
}

impl Scope {
    /// The wire name (`cluster`, `namespaces`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cluster => "cluster",
            Self::Namespaces => "namespaces",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cluster" => Some(Self::Cluster),
            "namespaces" => Some(Self::Namespaces),
            _ => None,
        }
    }
}

/// Which role a rule belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// `ever-one-cluster`.
    Cluster,
    /// `ever-one-workloads`.
    Workloads,
}

impl Role {
    /// The role's name in the cluster.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cluster => CLUSTER_ROLE,
            Self::Workloads => WORKLOADS_ROLE,
        }
    }
}

/// The cluster-wide role.
pub const CLUSTER_ROLE: &str = "ever-one-cluster";
/// The per-namespace role.
pub const WORKLOADS_ROLE: &str = "ever-one-workloads";
/// Ever One's own namespace in a cluster.
pub const SYSTEM_NAMESPACE: &str = "ever-one-system";
/// The service account the published YAML creates.
pub const SERVICE_ACCOUNT: &str = "ever-one";

/// One row of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    /// The role it belongs to.
    pub role: Role,
    /// The API group (`""` is the core group).
    pub group: &'static str,
    /// The resources (a subresource is `pods/exec`).
    pub resources: &'static [&'static str],
    /// The verbs.
    pub verbs: &'static [&'static str],
    /// Restricts the rule to objects of these names (the `bind` rule).
    pub names: &'static [&'static str],
    /// The rule's API group comes with an add-on: asked for only when the cluster has the group.
    pub optional: bool,
    /// An optional rule asked for when the cluster serves this group rather than the rule's own
    /// (a read only an add-on's workloads need, of a group every cluster has).
    pub asked_with: Option<&'static str>,
    /// A build's right (spec H11, `builder-kubernetes`): granted by the YAML, never asked by
    /// validation (a cluster need not take builds); the executor names it when a cluster refuses.
    pub builds: bool,
    /// Why Ever One needs it, in words a cluster's owner reads.
    pub why: &'static str,
}

const READ: &[&str] = &["get", "list", "watch"];
const ALL: &[&str] = &[
    "get", "list", "watch", "create", "update", "patch", "delete",
];

const fn cluster(
    group: &'static str,
    resources: &'static [&'static str],
    verbs: &'static [&'static str],
    why: &'static str,
) -> Rule {
    Rule {
        role: Role::Cluster,
        group,
        resources,
        verbs,
        names: &[],
        optional: false,
        asked_with: None,
        builds: false,
        why,
    }
}

const fn workloads(
    group: &'static str,
    resources: &'static [&'static str],
    verbs: &'static [&'static str],
    why: &'static str,
) -> Rule {
    Rule {
        role: Role::Workloads,
        group,
        resources,
        verbs,
        names: &[],
        optional: false,
        asked_with: None,
        builds: false,
        why,
    }
}

const fn optional(rule: Rule) -> Rule {
    Rule {
        optional: true,
        ..rule
    }
}

const fn for_builds(rule: Rule) -> Rule {
    Rule {
        builds: true,
        ..rule
    }
}

/// The table. Order is the order of the YAML.
pub const RULES: &[Rule] = &[
    // ── ever-one-cluster ────────────────────────────────────────────────────────────────────
    cluster(
        "",
        &["nodes"],
        READ,
        "discovery: node count, readiness, architecture, capacity and zones",
    ),
    cluster(
        "",
        &["namespaces"],
        &["get", "list", "watch", "create", "patch", "delete"],
        "a namespace per project environment; only namespaces Ever One created are deleted",
    ),
    cluster(
        "",
        &["persistentvolumes"],
        &["get", "patch"],
        "keeping a volume's data when its claim is removed (reclaim policy `Retain`)",
    ),
    cluster(
        "storage.k8s.io",
        &["storageclasses"],
        READ,
        "discovery: which storage a volume can use",
    ),
    cluster(
        "networking.k8s.io",
        &["ingressclasses"],
        READ,
        "discovery: how routes can be published",
    ),
    cluster(
        "node.k8s.io",
        &["runtimeclasses"],
        READ,
        "discovery: sandboxed runtimes",
    ),
    cluster(
        "apiextensions.k8s.io",
        &["customresourcedefinitions"],
        READ,
        "discovery: which operators are installed",
    ),
    optional(cluster(
        "gateway.networking.k8s.io",
        &["gatewayclasses"],
        READ,
        "discovery: Gateway API controllers",
    )),
    optional(cluster(
        "snapshot.storage.k8s.io",
        &["volumesnapshotclasses"],
        READ,
        "discovery: volume snapshots",
    )),
    optional(cluster(
        "cert-manager.io",
        &["clusterissuers"],
        READ,
        "discovery: certificate issuers a route can name",
    )),
    optional(cluster(
        "metrics.k8s.io",
        &["nodes"],
        &["get", "list"],
        "node usage, without reading every pod of the cluster",
    )),
    cluster(
        "rbac.authorization.k8s.io",
        &["rolebindings"],
        &["get", "list", "create", "patch", "delete"],
        "binding the workloads role in a namespace Ever One manages",
    ),
    Rule {
        role: Role::Cluster,
        group: "rbac.authorization.k8s.io",
        resources: &["clusterroles"],
        verbs: &["bind"],
        names: &[WORKLOADS_ROLE],
        optional: false,
        asked_with: None,
        builds: false,
        why: "…and only that role: Ever One cannot grant itself anything else",
    },
    // Spec 035 / H14: an operator's instances reach the API server, which a namespace's
    // policy otherwise denies; its address is read from this one slice.
    Rule {
        role: Role::Cluster,
        group: "discovery.k8s.io",
        resources: &["endpointslices"],
        verbs: &["get"],
        names: &["kubernetes"],
        optional: true,
        asked_with: Some("postgresql.cnpg.io"),
        builds: false,
        why: "the API server's address, so a database's operator pods may reach it",
    },
    // ── ever-one-workloads (per managed namespace) ──────────────────────────────────────────
    workloads(
        "apps",
        &["deployments", "statefulsets"],
        ALL,
        "the processes of a workload",
    ),
    workloads(
        "apps",
        &["replicasets"],
        READ,
        "which definition each running replica belongs to during a rollout",
    ),
    workloads(
        "",
        &["pods"],
        &["get", "list", "watch", "delete"],
        "readiness, restarts and last exits; removing a stuck replica",
    ),
    workloads("", &["pods/log"], &["get"], "log lines"),
    for_builds(workloads(
        "",
        &["pods"],
        &["create"],
        "a build's pod in `ever-builds`, on a cluster marked for builds",
    )),
    workloads(
        "",
        &["pods/exec", "pods/portforward"],
        &["create", "get"],
        "a terminal in a running process; forwarding a port",
    ),
    workloads(
        "",
        &["pods/ephemeralcontainers"],
        &["patch"],
        "a debug container next to a process",
    ),
    workloads(
        "",
        &[
            "services",
            "configmaps",
            "secrets",
            "serviceaccounts",
            "persistentvolumeclaims",
        ],
        ALL,
        "addresses, configuration, secret values at rollout time, storage claims",
    ),
    workloads(
        "",
        &["services/proxy"],
        &["get", "create"],
        "calling a process at its own address",
    ),
    workloads("", &["events"], READ, "why a replica does not start"),
    workloads(
        "",
        &["resourcequotas", "limitranges"],
        ALL,
        "the namespace's limits",
    ),
    workloads(
        "batch",
        &["jobs", "cronjobs"],
        ALL,
        "release commands and scheduled work",
    ),
    workloads(
        "autoscaling",
        &["horizontalpodautoscalers"],
        ALL,
        "scaling by load",
    ),
    workloads(
        "policy",
        &["poddisruptionbudgets"],
        ALL,
        "keeping a replica up while a node drains",
    ),
    workloads(
        "networking.k8s.io",
        &["networkpolicies", "ingresses"],
        ALL,
        "isolation between namespaces; routes on an ingress controller",
    ),
    workloads(
        "rbac.authorization.k8s.io",
        &["roles", "rolebindings"],
        ALL,
        "a workload's own service account rights",
    ),
    optional(workloads(
        "gateway.networking.k8s.io",
        &["httproutes", "grpcroutes", "tlsroutes", "gateways"],
        ALL,
        "routes on the Gateway API",
    )),
    optional(workloads(
        "gateway.networking.k8s.io",
        &["referencegrants"],
        &["get", "create"],
        "the named Service grant for an authenticated app route",
    )),
    optional(workloads(
        "cert-manager.io",
        &["certificates", "issuers"],
        ALL,
        "certificates for routes and for internal TLS",
    )),
    optional(workloads(
        "external-secrets.io",
        &["externalsecrets"],
        ALL,
        "secret values delivered by the cluster's own secret store",
    )),
    optional(workloads(
        "snapshot.storage.k8s.io",
        &["volumesnapshots"],
        ALL,
        "volume snapshots",
    )),
    optional(workloads(
        "postgresql.cnpg.io",
        &[
            "clusters",
            "databases",
            "poolers",
            "backups",
            "scheduledbackups",
        ],
        ALL,
        "managed Postgres through the cluster's operator",
    )),
    optional(workloads(
        "metrics.k8s.io",
        &["pods"],
        &["get", "list"],
        "CPU and memory of a workload's replicas",
    )),
];

/// One permission validation asks a cluster about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Needed {
    /// The role that grants it.
    pub role: &'static str,
    /// The API group.
    pub group: &'static str,
    /// The resource (with its subresource).
    pub resource: &'static str,
    /// The verb.
    pub verb: &'static str,
    /// The object name the rule is limited to, when it is.
    pub name: Option<&'static str>,
    /// Whether the group comes with an add-on.
    pub optional: bool,
    /// The group whose presence asks for an optional one, when not its own.
    pub asked_with: Option<&'static str>,
}

impl Needed {
    /// `verb resource[.group]`, as a person reads it (`patch networkpolicies.networking.k8s.io`).
    #[must_use]
    pub fn label(&self) -> String {
        if self.group.is_empty() {
            format!("{} {}", self.verb, self.resource)
        } else {
            format!("{} {}.{}", self.verb, self.resource, self.group)
        }
    }
}

/// Every permission of `scope`, one per verb and resource: what validation asks for.
#[must_use]
pub fn required(scope: Scope) -> Vec<Needed> {
    let mut out = Vec::new();
    for rule in RULES {
        if (scope == Scope::Namespaces && rule.role == Role::Cluster) || rule.builds {
            continue;
        }
        for resource in rule.resources {
            for verb in rule.verbs {
                out.push(Needed {
                    role: rule.role.name(),
                    group: rule.group,
                    resource,
                    verb,
                    name: rule.names.first().copied(),
                    optional: rule.optional,
                    asked_with: rule.asked_with,
                });
            }
        }
    }
    out
}

fn list(items: &[&str]) -> String {
    let quoted: Vec<String> = items.iter().map(|i| format!("\"{i}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

fn role_yaml(out: &mut String, role: Role) {
    let _ = write!(
        out,
        "---\napiVersion: rbac.authorization.k8s.io/v1\nkind: ClusterRole\nmetadata:\n  name: {}\n  labels:\n    app.kubernetes.io/managed-by: ever-one\nrules:\n",
        role.name()
    );
    for rule in RULES.iter().filter(|r| r.role == role) {
        let _ = writeln!(out, "  # {}", rule.why);
        let _ = writeln!(out, "  - apiGroups: {}", list(&[rule.group]));
        let _ = writeln!(out, "    resources: {}", list(rule.resources));
        if !rule.names.is_empty() {
            let _ = writeln!(out, "    resourceNames: {}", list(rule.names));
        }
        let _ = writeln!(out, "    verbs: {}", list(rule.verbs));
    }
}

fn subject(out: &mut String) {
    let _ = write!(
        out,
        "subjects:\n  - kind: ServiceAccount\n    name: {SERVICE_ACCOUNT}\n    namespace: {SYSTEM_NAMESPACE}\n"
    );
}

/// The YAML a cluster's owner applies to give Ever One exactly the access of `scope`: the system
/// namespace, a service account, the role or roles, and their bindings. Plain YAML, in a fixed
/// order, so it can be read and diffed.
#[must_use]
pub fn yaml(scope: Scope) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "# Ever One access to this cluster (scope: {}).\n\
         # Generated from the table Ever One also validates against: it asks for nothing else.\n\
         apiVersion: v1\nkind: Namespace\nmetadata:\n  name: {SYSTEM_NAMESPACE}\n  labels:\n    one.ever.co/managed: \"true\"\n\
         ---\napiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: {SERVICE_ACCOUNT}\n  namespace: {SYSTEM_NAMESPACE}\n",
        scope.as_str()
    );
    if scope == Scope::Cluster {
        role_yaml(&mut out, Role::Cluster);
        let _ = write!(
            out,
            "---\napiVersion: rbac.authorization.k8s.io/v1\nkind: ClusterRoleBinding\nmetadata:\n  name: {CLUSTER_ROLE}\nroleRef:\n  apiGroup: rbac.authorization.k8s.io\n  kind: ClusterRole\n  name: {CLUSTER_ROLE}\n"
        );
        subject(&mut out);
    }
    role_yaml(&mut out, Role::Workloads);
    let _ = write!(
        out,
        "---\n# Ever One's own namespace. {}\napiVersion: rbac.authorization.k8s.io/v1\nkind: RoleBinding\nmetadata:\n  name: {WORKLOADS_ROLE}\n  namespace: {SYSTEM_NAMESPACE}\nroleRef:\n  apiGroup: rbac.authorization.k8s.io\n  kind: ClusterRole\n  name: {WORKLOADS_ROLE}\n",
        match scope {
            Scope::Cluster => "In the namespaces it creates, Ever One adds this binding itself.",
            Scope::Namespaces =>
                "Copy this binding into every namespace you prepared for Ever One (change `metadata.namespace`).",
        }
    );
    subject(&mut out);
    let _ = write!(
        out,
        "---\n# Builds (spec H11): the namespace a cluster marked for builds runs them in.\n\
         apiVersion: v1\nkind: Namespace\nmetadata:\n  name: {BUILDS_NAMESPACE}\n  labels:\n    one.ever.co/managed: \"true\"\n\
         ---\napiVersion: rbac.authorization.k8s.io/v1\nkind: RoleBinding\nmetadata:\n  name: {WORKLOADS_ROLE}\n  namespace: {BUILDS_NAMESPACE}\nroleRef:\n  apiGroup: rbac.authorization.k8s.io\n  kind: ClusterRole\n  name: {WORKLOADS_ROLE}\n"
    );
    subject(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{CLUSTER_ROLE, RULES, Role, Scope, WORKLOADS_ROLE, required, yaml};

    #[test]
    fn the_yaml_grants_exactly_what_validation_asks_for() {
        for scope in [Scope::Cluster, Scope::Namespaces] {
            let text = yaml(scope);
            for need in required(scope) {
                assert!(
                    text.contains(&format!("\"{}\"", need.resource)),
                    "{scope:?}: the YAML does not grant {}",
                    need.label()
                );
            }
            // Every verb the YAML names is a verb some rule of the scope has.
            let verbs: BTreeSet<&str> = required(scope).iter().map(|n| n.verb).collect();
            for line in text
                .lines()
                .filter(|l| l.trim_start().starts_with("verbs:"))
            {
                for verb in line
                    .split(['[', ']', ',', '"', ' '])
                    .filter(|v| !v.is_empty() && *v != "verbs:")
                {
                    assert!(verbs.contains(verb), "{scope:?}: unknown verb {verb}");
                }
            }
        }
    }

    #[test]
    fn the_namespaces_scope_holds_no_cluster_wide_right() {
        let text = yaml(Scope::Namespaces);
        assert!(!text.contains("kind: ClusterRoleBinding"));
        assert!(!text.contains(&format!("name: {CLUSTER_ROLE}\n")));
        assert!(text.contains(&format!("name: {WORKLOADS_ROLE}\n")));
        assert!(
            required(Scope::Namespaces)
                .iter()
                .all(|n| n.role == WORKLOADS_ROLE)
        );
        // The control: the cluster scope has both.
        let cluster = yaml(Scope::Cluster);
        assert!(cluster.contains("kind: ClusterRoleBinding"));
        assert!(
            required(Scope::Cluster)
                .iter()
                .any(|n| n.role == CLUSTER_ROLE)
        );
    }

    /// Spec H11: a build's right is in the YAML (with the namespace builds run in and Ever One's
    /// binding there) but validation never asks for it, so a cluster need not take builds.
    #[test]
    fn a_builds_right_is_granted_but_never_asked_by_validation() {
        assert!(RULES.iter().any(|r| r.builds && r.resources == ["pods"]));
        for scope in [Scope::Cluster, Scope::Namespaces] {
            assert!(
                !required(scope)
                    .iter()
                    .any(|n| n.resource == "pods" && n.verb == "create"),
                "{scope:?}"
            );
            let text = yaml(scope);
            assert!(text.contains("kind: Namespace\nmetadata:\n  name: ever-builds\n"));
            assert!(text.contains("  name: ever-one-workloads\n  namespace: ever-builds\n"));
        }
    }

    #[test]
    fn the_cluster_role_reads_no_secret_and_binds_one_role_only() {
        for rule in RULES.iter().filter(|r| r.role == Role::Cluster) {
            assert!(
                !rule.resources.contains(&"secrets") && !rule.resources.contains(&"pods"),
                "the cluster-wide role must not read secrets or pods"
            );
            assert!(!rule.verbs.contains(&"*") && !rule.resources.contains(&"*"));
            if rule.verbs.contains(&"bind") {
                assert_eq!(rule.names, [WORKLOADS_ROLE]);
            }
        }
        assert!(
            RULES
                .iter()
                .all(|r| !r.verbs.contains(&"escalate") && !r.verbs.contains(&"impersonate")),
            "no rule escalates or impersonates"
        );
    }

    #[test]
    fn the_table_has_the_rows_other_specs_count_on() {
        let has = |group: &str, resource: &str, verb: &str| {
            required(Scope::Cluster)
                .iter()
                .any(|n| n.group == group && n.resource == resource && n.verb == verb)
        };
        assert!(has("", "pods/exec", "create"));
        assert!(
            has("", "pods/ephemeralcontainers", "patch"),
            "debug sessions"
        );
        assert!(has("metrics.k8s.io", "pods", "list"), "metrics");
        assert!(has("networking.k8s.io", "networkpolicies", "patch"));
        assert!(
            has("postgresql.cnpg.io", "clusters", "create"),
            "managed databases"
        );
        assert!(
            !has("", "nodes/proxy", "get"),
            "the kubelet API is opt-in, not in the table"
        );
    }

    #[test]
    fn the_yaml_is_stable() {
        assert_eq!(yaml(Scope::Cluster), yaml(Scope::Cluster));
        assert!(
            yaml(Scope::Cluster).starts_with("# Ever One access to this cluster (scope: cluster).")
        );
        assert_eq!(Scope::parse("namespaces"), Some(Scope::Namespaces));
        assert_eq!(Scope::parse("everything"), None);
    }
}
