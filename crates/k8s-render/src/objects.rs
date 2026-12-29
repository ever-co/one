//! Rendered objects and the order they are applied in (spec 028 / H07 decisions 2 and 21).
//!
//! An [`Object`] is one Kubernetes object as JSON plus what every mode needs to know about it
//! without parsing it again: its kind's REST address and the phase it is applied in. An
//! [`ObjectSet`] is a render's whole output, sorted by phase, kind and name, so the same input
//! always gives the same list.

use serde_json::Value;

/// When an object is applied, relative to the others (decision 21). One batch per phase; a later
/// phase may rely on every earlier one being in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Phase {
    /// The namespace.
    Namespace,
    /// Access and limits: RBAC, quota, limit range, network policy.
    Policy,
    /// Configuration: pull and environment Secrets, config maps.
    Config,
    /// Storage claims.
    Storage,
    /// Deployments and stateful sets.
    Workloads,
    /// Services.
    Services,
    /// Routes and certificates.
    Routes,
    /// Autoscalers and disruption budgets.
    Scaling,
}

impl Phase {
    /// Every phase, in apply order.
    pub const ALL: [Self; 8] = [
        Self::Namespace,
        Self::Policy,
        Self::Config,
        Self::Storage,
        Self::Workloads,
        Self::Services,
        Self::Routes,
        Self::Scaling,
    ];

    /// The phase's name in plans and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Namespace => "namespace",
            Self::Policy => "policy",
            Self::Config => "config",
            Self::Storage => "storage",
            Self::Workloads => "workloads",
            Self::Services => "services",
            Self::Routes => "routes",
            Self::Scaling => "scaling",
        }
    }
}

/// What the API server needs to address a kind: its group and version, its plural resource name,
/// and whether its objects live in a namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindInfo {
    /// `v1`, `apps/v1`, …
    pub api_version: &'static str,
    /// `Deployment`, …
    pub kind: &'static str,
    /// The plural resource name in the REST path.
    pub plural: &'static str,
    /// Whether objects of the kind live in a namespace.
    pub namespaced: bool,
    /// The phase objects of the kind are applied in.
    pub phase: Phase,
}

const fn kind(
    api_version: &'static str,
    kind: &'static str,
    plural: &'static str,
    namespaced: bool,
    phase: Phase,
) -> KindInfo {
    KindInfo {
        api_version,
        kind,
        plural,
        namespaced,
        phase,
    }
}

/// Every kind a render of this crate writes. A kind that is not here cannot be rendered: adding
/// an object kind starts with a row.
pub const KINDS: &[KindInfo] = &[
    kind("v1", "Namespace", "namespaces", false, Phase::Namespace),
    kind(
        "rbac.authorization.k8s.io/v1",
        "RoleBinding",
        "rolebindings",
        true,
        Phase::Policy,
    ),
    kind("v1", "ResourceQuota", "resourcequotas", true, Phase::Policy),
    kind("v1", "LimitRange", "limitranges", true, Phase::Policy),
    kind(
        "cert-manager.io/v1",
        "Issuer",
        "issuers",
        true,
        Phase::Policy,
    ),
    kind(
        "networking.k8s.io/v1",
        "NetworkPolicy",
        "networkpolicies",
        true,
        Phase::Policy,
    ),
    kind("v1", "Secret", "secrets", true, Phase::Config),
    kind("v1", "ConfigMap", "configmaps", true, Phase::Config),
    kind(
        "v1",
        "PersistentVolumeClaim",
        "persistentvolumeclaims",
        true,
        Phase::Storage,
    ),
    kind(
        "apps/v1",
        "Deployment",
        "deployments",
        true,
        Phase::Workloads,
    ),
    kind(
        "apps/v1",
        "StatefulSet",
        "statefulsets",
        true,
        Phase::Workloads,
    ),
    kind("batch/v1", "Job", "jobs", true, Phase::Workloads),
    // Spec 035 / H14 decision 11: a database an operator runs. The `Database` follows the
    // `Cluster` it belongs to.
    kind(
        "postgresql.cnpg.io/v1",
        "Cluster",
        "clusters",
        true,
        Phase::Workloads,
    ),
    kind("v1", "Service", "services", true, Phase::Services),
    kind(
        "postgresql.cnpg.io/v1",
        "Database",
        "databases",
        true,
        Phase::Services,
    ),
    kind(
        "gateway.networking.k8s.io/v1",
        "ReferenceGrant",
        "referencegrants",
        true,
        Phase::Routes,
    ),
    kind(
        "gateway.networking.k8s.io/v1",
        "HTTPRoute",
        "httproutes",
        true,
        Phase::Routes,
    ),
    kind(
        "networking.k8s.io/v1",
        "Ingress",
        "ingresses",
        true,
        Phase::Routes,
    ),
    kind(
        "policy/v1",
        "PodDisruptionBudget",
        "poddisruptionbudgets",
        true,
        Phase::Scaling,
    ),
    kind(
        "autoscaling/v2",
        "HorizontalPodAutoscaler",
        "horizontalpodautoscalers",
        true,
        Phase::Scaling,
    ),
];

/// The row for a kind.
#[must_use]
pub fn kind_info(api_version: &str, kind: &str) -> Option<&'static KindInfo> {
    KINDS
        .iter()
        .find(|k| k.api_version == api_version && k.kind == kind)
}

/// The REST path of a kind's collection: `/api/v1/namespaces/<ns>/secrets`,
/// `/apis/apps/v1/namespaces/<ns>/deployments`, `/api/v1/namespaces`.
#[must_use]
pub fn collection_path(info: &KindInfo, namespace: Option<&str>) -> String {
    let root = if info.api_version.contains('/') {
        format!("/apis/{}", info.api_version)
    } else {
        format!("/api/{}", info.api_version)
    };
    match namespace.filter(|_| info.namespaced) {
        Some(ns) => format!("{root}/namespaces/{ns}/{}", info.plural),
        None => format!("{root}/{}", info.plural),
    }
}

/// One rendered object.
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    /// The kind's row.
    pub info: &'static KindInfo,
    /// The namespace, for a namespaced kind.
    pub namespace: Option<String>,
    /// The object's name.
    pub name: String,
    /// The object itself.
    pub body: Value,
}

impl Object {
    /// Wraps a rendered body. `None` when the body's kind is not in [`KINDS`] or it has no name:
    /// a render that writes such an object is a defect, caught by the render's tests.
    #[must_use]
    pub fn from_body(body: Value) -> Option<Self> {
        let info = kind_info(body["apiVersion"].as_str()?, body["kind"].as_str()?)?;
        let name = body["metadata"]["name"].as_str()?.to_owned();
        let namespace = body["metadata"]["namespace"].as_str().map(str::to_owned);
        if info.namespaced != namespace.is_some() {
            return None;
        }
        Some(Self {
            info,
            namespace,
            name,
            body,
        })
    }

    /// The object's own REST path (what a server-side apply patches).
    #[must_use]
    pub fn path(&self) -> String {
        format!(
            "{}/{}",
            collection_path(self.info, self.namespace.as_deref()),
            self.name
        )
    }

    /// `Kind name`, for plans and messages.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{} {}", self.info.kind, self.name)
    }

    /// What identifies the object in a cluster: its API version, kind, namespace and name.
    #[must_use]
    pub fn key(&self) -> ObjectKey {
        ObjectKey {
            api_version: self.info.api_version.to_owned(),
            kind: self.info.kind.to_owned(),
            namespace: self.namespace.clone().unwrap_or_default(),
            name: self.name.clone(),
        }
    }
}

/// What identifies an object in a cluster (the inventory's key).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectKey {
    /// `v1`, `apps/v1`, …
    pub api_version: String,
    /// `Deployment`, …
    pub kind: String,
    /// The namespace; empty for a cluster-scoped object.
    pub namespace: String,
    /// The name.
    pub name: String,
}

impl ObjectKey {
    /// The object's REST path; `None` for a kind this crate does not know.
    #[must_use]
    pub fn path(&self) -> Option<String> {
        let info = kind_info(&self.api_version, &self.kind)?;
        let namespace = (!self.namespace.is_empty()).then_some(self.namespace.as_str());
        Some(format!(
            "{}/{}",
            collection_path(info, namespace),
            self.name
        ))
    }
}

/// A render's output: every object, sorted by phase, then kind, then name.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ObjectSet {
    objects: Vec<Object>,
}

impl ObjectSet {
    /// Sorts `objects` into a set.
    #[must_use]
    pub fn new(mut objects: Vec<Object>) -> Self {
        objects.sort_by(|a, b| {
            (a.info.phase, a.info.kind, &a.namespace, &a.name).cmp(&(
                b.info.phase,
                b.info.kind,
                &b.namespace,
                &b.name,
            ))
        });
        Self { objects }
    }

    /// Every object, in apply order.
    #[must_use]
    pub fn objects(&self) -> &[Object] {
        &self.objects
    }

    /// The objects of one phase, in order.
    pub fn phase(&self, phase: Phase) -> impl Iterator<Item = &Object> {
        self.objects.iter().filter(move |o| o.info.phase == phase)
    }

    /// The first object of a kind with a name.
    #[must_use]
    pub fn find(&self, kind: &str, name: &str) -> Option<&Object> {
        self.objects
            .iter()
            .find(|o| o.info.kind == kind && o.name == name)
    }

    /// Every object of a kind.
    pub fn of_kind<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Object> {
        self.objects.iter().filter(move |o| o.info.kind == kind)
    }

    /// The identity of every object.
    #[must_use]
    pub fn keys(&self) -> Vec<ObjectKey> {
        self.objects.iter().map(Object::key).collect()
    }

    /// Whether the set is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// How many objects it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.objects.len()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{KINDS, Object, ObjectSet, Phase, collection_path, kind_info};

    #[test]
    fn paths_follow_the_api_servers_layout() {
        let deployment = kind_info("apps/v1", "Deployment").unwrap();
        assert_eq!(
            collection_path(deployment, Some("shop")),
            "/apis/apps/v1/namespaces/shop/deployments"
        );
        let secret = kind_info("v1", "Secret").unwrap();
        assert_eq!(
            collection_path(secret, Some("shop")),
            "/api/v1/namespaces/shop/secrets"
        );
        let namespace = kind_info("v1", "Namespace").unwrap();
        assert_eq!(
            collection_path(namespace, Some("ignored")),
            "/api/v1/namespaces"
        );
        assert!(
            kind_info("v1", "Pod").is_none(),
            "a render never writes a bare pod"
        );
    }

    #[test]
    fn every_kind_is_listed_once_and_phases_are_ordered() {
        for (i, a) in KINDS.iter().enumerate() {
            for b in &KINDS[i + 1..] {
                assert!(
                    (a.api_version, a.kind) != (b.api_version, b.kind),
                    "{} is listed twice",
                    a.kind
                );
            }
        }
        let mut sorted = Phase::ALL;
        sorted.sort();
        assert_eq!(sorted, Phase::ALL);
    }

    #[test]
    fn a_set_is_sorted_by_phase_kind_and_name_whatever_order_it_was_built_in() {
        let object = |api: &str, kind: &str, name: &str, ns: Option<&str>| {
            let mut body = json!({ "apiVersion": api, "kind": kind, "metadata": { "name": name } });
            if let Some(ns) = ns {
                body["metadata"]["namespace"] = json!(ns);
            }
            Object::from_body(body).unwrap()
        };
        let set = ObjectSet::new(vec![
            object("v1", "Service", "web", Some("shop")),
            object("apps/v1", "Deployment", "web", Some("shop")),
            object("v1", "Secret", "b", Some("shop")),
            object("v1", "Namespace", "shop", None),
            object("v1", "Secret", "a", Some("shop")),
        ]);
        let labels: Vec<String> = set.objects().iter().map(Object::label).collect();
        assert_eq!(
            labels,
            [
                "Namespace shop",
                "Secret a",
                "Secret b",
                "Deployment web",
                "Service web"
            ]
        );
        assert_eq!(
            set.find("Deployment", "web").unwrap().path(),
            "/apis/apps/v1/namespaces/shop/deployments/web"
        );
        assert_eq!(set.phase(Phase::Config).count(), 2);
        assert_eq!(set.keys()[0].path().unwrap(), "/api/v1/namespaces/shop");
    }

    #[test]
    fn a_body_of_an_unknown_kind_or_without_its_namespace_is_not_an_object() {
        assert!(
            Object::from_body(
                json!({ "apiVersion": "v1", "kind": "Pod", "metadata": { "name": "x" } })
            )
            .is_none()
        );
        // A namespaced kind without a namespace, and the reverse.
        assert!(
            Object::from_body(
                json!({ "apiVersion": "v1", "kind": "Secret", "metadata": { "name": "x" } })
            )
            .is_none()
        );
        assert!(
            Object::from_body(json!({ "apiVersion": "v1", "kind": "Namespace",
                                      "metadata": { "name": "x", "namespace": "y" } }))
            .is_none()
        );
    }
}
