//! The `standard` render (spec 028 / H07 decisions 10–14, 22a, 24): a target-neutral workload →
//! the Kubernetes objects that run it in one namespace.
//!
//! Per process: a `Deployment` and, when it listens, a `Service`. Pods follow decision 11 on
//! every target (non-root, uid/gid 10001 unless the image names a numeric user, seccomp
//! `RuntimeDefault`, no privilege escalation, every capability dropped, no service-account token,
//! a read-only root with an `emptyDir` at `/tmp`, no service links). Rollouts never take a ready
//! replica away before its replacement is ready (`maxUnavailable: 0`), except a singleton's
//! (spec 026 / H05 decision 14): it never runs twice, so its Deployment recreates, stopping the
//! replica before the new one starts.
//!
//! **What the objects carry.** Every object has decision 24's labels. A Deployment's metadata
//! holds the process's hashes (`one.ever.co/spec-hash`, `…/template-hash`, `…/image-digest`),
//! which the cluster copies to its `ReplicaSet`s, so an observation can say which definition each
//! replica runs. The pod template holds only what does not change with the replica count
//! (`template-hash`, `image-digest`): scaling never restarts a pod, any other change rolls them.
//!
//! **A helper only its app reaches** (spec 089 / H68 decision 12, [`Process::reach`]): its pods
//! carry `one.ever.co/reach=app`, which the namespace lets nothing into
//! ([`policy::reach_network_policy`]), and the workload gets one more `NetworkPolicy`
//! ([`reach_policy`]) that lets in the workload's own pods alone and lets them out exactly as the
//! namespace's policy does. A workload with no such process renders exactly as before.
//!
//! **What it refuses, by name.** A part of the workload the render cannot express on Kubernetes
//! yet is refused, never dropped: secret references (resolved just in time by the adapter, which
//! passes them in [`Context::secret_env`]), file mounts, volumes (spec H13), jobs (spec H19), a
//! process that is not restarted `always`, and a route feature the cluster's controller cannot
//! express ([`crate::routes`]).

use std::collections::BTreeMap;

use ever_one_deploy_api::workload::{
    EnvVar, Exposure, Probe, ProbeKind, Process, Protocol, RestartPolicy, SECRET_REFS_ANNOTATION,
    SecretPiece, SecretRef, Workload, sha256,
};
use ever_one_deploy_api::workload_target::template_hash;
use serde_json::{Map, Value, json};

use crate::names::{self, annotation, label};
use crate::objects::{Object, ObjectSet};
use crate::policy;
use crate::routes::{self, RouteApi};
use crate::scaling;
use crate::tls::Tls;

/// The uid and gid a process runs as unless its image names a numeric user (decision 11).
pub const RUN_AS: u32 = 10_001;

/// How strictly pods are held (decision 11; spec H30 adds levels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Security {
    /// Pod Security Admission `restricted`: the default on every target.
    #[default]
    Restricted,
    /// `baseline`: only for a process that asks to run as root or with a writable root, on a
    /// cluster the workspace brought.
    Baseline,
}

impl Security {
    /// The Pod Security Admission level's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Restricted => "restricted",
            Self::Baseline => "baseline",
        }
    }
}

/// Whose workload it is: the ids decision 24's labels carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    /// The workspace's id.
    pub workspace: String,
    /// The project's id.
    pub project: String,
    /// The environment's id.
    pub environment: String,
    /// The resource's id.
    pub resource: String,
    /// A per-ref instance, when it is not the environment's own.
    pub instance: Option<String>,
}

/// Everything the render needs besides the workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// The namespace the objects go to.
    pub namespace: String,
    /// The owner.
    pub owner: Owner,
    /// The release that applies them (object metadata only).
    pub release: Option<String>,
    /// How strictly pods are held.
    pub security: Security,
    /// Where pods may run (per-cluster dedication, decision 24).
    pub node_selector: BTreeMap<String, String>,
    /// The taints pods tolerate.
    pub tolerations: Vec<Value>,
    /// Pull secrets (one per registry, rendered by the adapter).
    pub pull_secrets: Vec<String>,
    /// Secret values resolved just in time, per process: `(variable, Secret name)` pairs the
    /// render references through `secretKeyRef` (the Secret itself is rendered by the adapter).
    pub secret_env: BTreeMap<String, BTreeMap<String, String>>,
    /// How the cluster publishes routes.
    pub route_api: RouteApi,
    /// How the cluster's routes get TLS.
    pub tls: Tls,
    /// Address ranges the cluster's owner lets workloads reach (the namespace's policy allows
    /// them; a helper's own policy allows them too, spec 089 / H68 decision 12).
    pub egress_allow: Vec<String>,
}

impl Context {
    /// A context with no release, no node selection, no pull or env secrets.
    #[must_use]
    pub fn new(namespace: impl Into<String>, owner: Owner) -> Self {
        Self {
            namespace: namespace.into(),
            owner,
            release: None,
            security: Security::Restricted,
            node_selector: BTreeMap::new(),
            tolerations: Vec::new(),
            pull_secrets: Vec::new(),
            secret_env: BTreeMap::new(),
            route_api: RouteApi::None,
            tls: Tls::default(),
            egress_allow: Vec::new(),
        }
    }

    /// The resource's object name.
    #[must_use]
    pub fn resource_name(&self) -> String {
        names::resource_name(&self.owner.resource)
    }

    /// The labels that select the resource's objects (and nothing of another resource or ref).
    #[must_use]
    pub fn selector(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        out.insert(
            label::RESOURCE.to_owned(),
            names::label_value(&self.owner.resource),
        );
        if let Some(instance) = &self.owner.instance {
            out.insert(label::REF.to_owned(), names::label_value(instance));
        }
        out
    }

    /// A label selector query (`one.ever.co/resource=…[,one.ever.co/ref=…]`) for the
    /// resource's objects.
    #[must_use]
    pub fn selector_query(&self) -> String {
        self.selector()
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    fn labels(&self, process: Option<&str>) -> Map<String, Value> {
        let mut out = Map::new();
        let mut put = |k: &str, v: String| {
            out.insert(k.to_owned(), Value::String(v));
        };
        put(label::MANAGED_BY, names::MANAGED_BY.to_owned());
        put(label::NAME, self.resource_name());
        put(label::INSTANCE, names::label_value(&self.owner.resource));
        put(label::WORKSPACE, names::label_value(&self.owner.workspace));
        put(label::PROJECT, names::label_value(&self.owner.project));
        put(
            label::ENVIRONMENT,
            names::label_value(&self.owner.environment),
        );
        put(label::RESOURCE, names::label_value(&self.owner.resource));
        if let Some(instance) = &self.owner.instance {
            put(label::REF, names::label_value(instance));
        }
        if let Some(process) = process {
            put(label::COMPONENT, names::label_value(process));
            put(label::PROCESS, names::label_value(process));
        }
        out
    }
}

/// The object name of one process's Deployment and Service.
#[must_use]
pub fn process_object_name(cx: &Context, process: &str) -> String {
    names::child_name(&cx.resource_name(), process)
}

/// One process's secret values on a cluster (decision 14): the Secret they live in and the
/// reference of each variable. The name, `<resource>-<process>-env-<hash8>`, is a hash of the
/// references alone, so a plan, an apply and a drift checkup name it alike without a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvSecret {
    /// The process.
    pub process: String,
    /// The Secret's name.
    pub name: String,
    /// Each variable's reference.
    pub refs: BTreeMap<String, SecretRef>,
    /// Whether every piece is pinned to a version: such a Secret never changes, so it is
    /// immutable and a rollback reads what its release read. A piece with no version (a database
    /// output's current value) can change under the same references, so its Secret is not.
    pub pinned: bool,
}

/// The Secrets `workload`'s processes read their secret values from (decision 14), one per
/// process that has any; a reference by name (nothing pinned) is refused by variable, as a node
/// refuses it: a new release pins where its value lives.
///
/// # Errors
/// The refusals, by name.
pub fn env_secrets(workload: &Workload, cx: &Context) -> Result<Vec<EnvSecret>, Refusals> {
    let mut out = Vec::new();
    let mut refused = Vec::new();
    for process in &workload.processes {
        let refs: BTreeMap<String, SecretRef> = process
            .env
            .iter()
            .filter_map(|v| v.secret_ref.clone().map(|r| (v.name.clone(), r)))
            .collect();
        if refs.is_empty() {
            continue;
        }
        for (var, reference) in &refs {
            if reference.pinned.is_empty() {
                refused.push(format!(
                    "processes/{}/env/{var}: a reference by name; a new release pins where its value lives",
                    process.name
                ));
            }
        }
        let pinned = refs.values().all(|r| {
            r.pinned.iter().all(|piece| match piece {
                SecretPiece::Secret(address) => address.version.is_some(),
                SecretPiece::Text(_) => true,
            })
        });
        let basis = serde_json::to_string(&refs).unwrap_or_default();
        let hash: String = sha256(&basis)
            .trim_start_matches("sha256:")
            .chars()
            .take(8)
            .collect();
        out.push(EnvSecret {
            process: process.name.clone(),
            name: names::child_name(&cx.resource_name(), &format!("{}-env-{hash}", process.name)),
            refs,
            pinned,
        });
    }
    if refused.is_empty() {
        Ok(out)
    } else {
        Err(refused)
    }
}

/// `cx` with `secrets` as its [`Context::secret_env`]: what the render references.
#[must_use]
pub fn with_env_secrets(cx: &Context, secrets: &[EnvSecret]) -> Context {
    let mut out = cx.clone();
    for secret in secrets {
        out.secret_env.insert(
            secret.process.clone(),
            secret
                .refs
                .keys()
                .map(|var| (var.clone(), secret.name.clone()))
                .collect(),
        );
    }
    out
}

/// The Secret object of `secret` holding `values` (decision 14): the resource's labels, `Opaque`,
/// immutable when every piece is pinned. Its values are read just in time by the caller; the
/// object goes to the cluster and nowhere else.
#[must_use]
pub fn env_secret_object(
    cx: &Context,
    secret: &EnvSecret,
    values: &BTreeMap<String, String>,
) -> Value {
    let mut body = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": secret.name,
            "namespace": cx.namespace,
            "labels": cx.labels(Some(&secret.process)),
        },
        "type": "Opaque",
        "stringData": values,
    });
    if secret.pinned {
        body["immutable"] = json!(true);
    }
    body
}

/// What a cluster target needs to know of an operator that runs a workload's objects (spec 035 /
/// H14, H07): where it runs by default (its own release's namespace) and the port its instances
/// answer it on. A namespace's default policy denies both the operator's calls to its instances and
/// their calls to the API server, so such a workload gets a policy of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatorProfile {
    /// The API group of the operator's kinds.
    pub api_group: &'static str,
    /// The namespace the operator runs in.
    pub namespace: &'static str,
    /// The port its instances answer the operator on.
    pub instance_port: u16,
}

/// The operators a workload's objects may be run by.
pub const OPERATORS: &[OperatorProfile] = &[OperatorProfile {
    api_group: "postgresql.cnpg.io",
    namespace: "cnpg-system",
    instance_port: 8000,
}];

/// The operator that runs `workload`'s objects, when one of them is an operator's kind.
#[must_use]
pub fn operator_profile(workload: &Workload) -> Option<&'static OperatorProfile> {
    OPERATORS.iter().find(|p| {
        workload.cluster_objects.iter().any(|o| {
            o["apiVersion"]
                .as_str()
                .and_then(|v| v.split_once('/'))
                .is_some_and(|(group, _)| group == p.api_group)
        })
    })
}

/// A `Secret` of [`Workload::cluster_objects`] whose keys a cluster target fills just in time
/// from the references its [`SECRET_REFS_ANNOTATION`] names.
#[derive(Debug, Clone, PartialEq)]
pub struct OperatorSecret {
    /// The object as rendered: namespace and labels set, no value.
    pub body: Value,
    /// Each key's reference.
    pub refs: BTreeMap<String, SecretRef>,
}

/// The objects of a workload an operator runs (spec 035 / H14 decision 11, the kind's
/// [`Workload::cluster_objects`]) in `cx`'s namespace with the resource's labels: the objects to
/// apply as they are, and the `Secret`s to fill from their references first (applied only by an
/// apply, which reads the values; never by a drift checkup, which would empty them). An object of
/// a kind this crate does not apply, or with a namespace of its own, is refused by its position.
///
/// # Errors
/// The refusals, by name.
pub fn operator(
    workload: &Workload,
    cx: &Context,
) -> Result<(ObjectSet, Vec<OperatorSecret>), Refusals> {
    let mut objects = Vec::new();
    let mut secrets = Vec::new();
    let mut refused = Vec::new();
    for (i, object) in workload.cluster_objects.iter().enumerate() {
        let api_version = object["apiVersion"].as_str().unwrap_or_default();
        let kind = object["kind"].as_str().unwrap_or_default();
        if crate::objects::kind_info(api_version, kind).is_none() {
            refused.push(format!(
                "cluster_objects/{i}: `{api_version}` `{kind}` is not a kind a cluster target applies"
            ));
            continue;
        }
        if object["metadata"]["namespace"].is_string() {
            refused.push(format!(
                "cluster_objects/{i}: an object takes the resource's namespace, never its own"
            ));
            continue;
        }
        let mut body = object.clone();
        body["metadata"]["namespace"] = json!(cx.namespace);
        let mut labels = cx.labels(None);
        if let Some(own) = object["metadata"]["labels"].as_object() {
            for (k, v) in own {
                labels.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        body["metadata"]["labels"] = Value::Object(labels);
        // The operator's instances carry the resource's labels (its policy selects them).
        if kind == "Cluster" && api_version.starts_with("postgresql.cnpg.io/") {
            for (k, v) in cx.selector() {
                body["spec"]["inheritedMetadata"]["labels"][k] = Value::String(v);
            }
        }
        let refs = object["metadata"]["annotations"][SECRET_REFS_ANNOTATION]
            .as_str()
            .filter(|_| kind == "Secret");
        match refs {
            Some(text) => match serde_json::from_str::<BTreeMap<String, SecretRef>>(text) {
                Ok(refs) => secrets.push(OperatorSecret { body, refs }),
                Err(e) => refused.push(format!(
                    "cluster_objects/{i}: its secret references do not read: {e}"
                )),
            },
            None => objects.extend(Object::from_body(body)),
        }
    }
    if refused.is_empty() {
        Ok((ObjectSet::new(objects), secrets))
    } else {
        Err(refused)
    }
}

/// The namespace object of a managed namespace (decision 10): labelled for Ever One and Pod
/// Security Admission at `security`.
#[must_use]
pub fn namespace(name: &str, owner: &Owner, security: Security) -> Value {
    let level = security.as_str();
    json!({
        "apiVersion": "v1",
        "kind": "Namespace",
        "metadata": {
            "name": name,
            "labels": {
                label::MANAGED_BY: names::MANAGED_BY,
                label::MANAGED: "true",
                label::WORKSPACE: names::label_value(&owner.workspace),
                label::PROJECT: names::label_value(&owner.project),
                label::ENVIRONMENT: names::label_value(&owner.environment),
                "pod-security.kubernetes.io/enforce": level,
                "pod-security.kubernetes.io/warn": level,
                "pod-security.kubernetes.io/audit": level,
            },
        },
    })
}

/// Why a workload cannot be rendered: one line per part, naming it.
pub type Refusals = Vec<String>;

fn refusals(workload: &Workload, cx: &Context) -> Refusals {
    let mut out = Vec::new();
    if !workload.volumes.is_empty() {
        out.push(
            "volumes: volumes on clusters are spec H13's and not in this build yet".to_owned(),
        );
    }
    if !workload.jobs.is_empty() {
        out.push("jobs: jobs on clusters are spec H19's and not in this build yet".to_owned());
    }
    for p in &workload.processes {
        if p.restart != RestartPolicy::Always {
            out.push(format!(
                "processes/{}: a process that is not restarted `always` is a job (spec H19)",
                p.name
            ));
        }
        if !p.mounts.is_empty() {
            out.push(format!(
                "processes/{}: volume mounts are spec H13's",
                p.name
            ));
        }
        if !p.files.is_empty() {
            out.push(format!(
                "processes/{}: file mounts are not in this build yet",
                p.name
            ));
        }
        for var in &p.env {
            let resolved = cx
                .secret_env
                .get(&p.name)
                .is_some_and(|m| m.contains_key(&var.name));
            if var.secret_ref.is_some() && !resolved {
                out.push(format!(
                    "processes/{}/env/{}: a secret value is resolved when it is applied",
                    p.name, var.name
                ));
            }
            if var.resource_ref.is_some() {
                out.push(format!(
                    "processes/{}/env/{}: a reference to another resource's output is resolved before render",
                    p.name, var.name
                ));
            }
        }
        for port in &p.ports {
            if port.name.len() > 15 {
                out.push(format!(
                    "processes/{}/ports/{}: a port's name is at most 15 characters on Kubernetes",
                    p.name, port.name
                ));
            }
        }
    }
    out
}

fn probe(probe: &Probe, process: &Process) -> Value {
    let mut out = match probe.kind {
        ProbeKind::Http => json!({ "httpGet": {
            "path": probe.path.clone().unwrap_or_else(|| "/".to_owned()),
            "port": probe.port.clone().or_else(|| process.ports.first().map(|p| p.name.clone())).unwrap_or_default(),
        } }),
        ProbeKind::Tcp => json!({ "tcpSocket": {
            "port": probe.port.clone().or_else(|| process.ports.first().map(|p| p.name.clone())).unwrap_or_default(),
        } }),
        ProbeKind::Exec => json!({ "exec": { "command": probe.command } }),
    };
    out["periodSeconds"] = json!(probe.period_seconds.max(1));
    out["timeoutSeconds"] = json!(probe.timeout_seconds.max(1));
    out["failureThreshold"] = json!(probe.failure_threshold.max(1));
    out
}

fn env(vars: &[EnvVar], secrets: Option<&BTreeMap<String, String>>) -> Vec<Value> {
    vars.iter()
        .filter_map(|var| {
            if let Some(value) = &var.value {
                return Some(json!({ "name": var.name, "value": value }));
            }
            secrets.and_then(|m| m.get(&var.name)).map(|secret| {
                json!({ "name": var.name,
                        "valueFrom": { "secretKeyRef": { "name": secret, "key": var.name } } })
            })
        })
        .collect()
}

fn resources(process: &Process) -> Value {
    let mut values = Map::new();
    if process.resources.cpu_millis > 0 {
        values.insert(
            "cpu".into(),
            json!(format!("{}m", process.resources.cpu_millis)),
        );
    }
    if process.resources.memory_mib > 0 {
        values.insert(
            "memory".into(),
            json!(format!("{}Mi", process.resources.memory_mib)),
        );
    }
    if let Some(mib) = process.resources.ephemeral_mib {
        values.insert("ephemeral-storage".into(), json!(format!("{mib}Mi")));
    }
    if values.is_empty() {
        // The namespace's LimitRange gives a default.
        json!({})
    } else {
        json!({ "requests": values.clone(), "limits": values })
    }
}

/// The uid the image names, when it is a number other than 0.
fn numeric_user(process: &Process) -> Option<u32> {
    process
        .user
        .as_deref()
        .and_then(|u| u.split(':').next())
        .and_then(|u| u.parse().ok())
        .filter(|u| *u != 0)
}

/// The process's container: its image by digest, its environment, ports, probes and size, and
/// decision 11's container security.
fn container(process: &Process, cx: &Context) -> Value {
    let image = format!(
        "{}/{}@{}",
        process.image.registry, process.image.repository, process.image.digest
    );
    let mut container = json!({
        "name": names::dns_safe(&process.name),
        "image": image,
        "imagePullPolicy": "IfNotPresent",
        "env": env(&process.env, cx.secret_env.get(&process.name)),
        "ports": process.ports.iter().map(|p| json!({
            "name": p.name,
            "containerPort": p.port,
            "protocol": match p.protocol { Protocol::Tcp => "TCP", Protocol::Udp => "UDP" },
        })).collect::<Vec<_>>(),
        "resources": resources(process),
        "securityContext": {
            "allowPrivilegeEscalation": false,
            "readOnlyRootFilesystem": true,
            "runAsNonRoot": true,
            "capabilities": { "drop": ["ALL"] },
        },
        "volumeMounts": [{ "name": "tmp", "mountPath": "/tmp" }],
    });
    if !process.command.is_empty() {
        container["command"] = json!(process.command);
    }
    if !process.args.is_empty() {
        container["args"] = json!(process.args);
    }
    for (key, probe_def) in [
        ("startupProbe", &process.probes.startup),
        ("livenessProbe", &process.probes.liveness),
        ("readinessProbe", &process.probes.readiness),
    ] {
        if let Some(def) = probe_def {
            container[key] = probe(def, process);
        }
    }
    container
}

fn deployment(workload: &Workload, process: &Process, cx: &Context) -> Value {
    let name = process_object_name(cx, &process.name);
    let hashes = workload.process_hashes();
    let template = template_hash(process);
    let mut selector = cx.selector();
    selector.insert(label::PROCESS.to_owned(), names::label_value(&process.name));
    let mut pod_labels = cx.labels(Some(&process.name));
    for (k, v) in &selector {
        pod_labels.insert(k.clone(), Value::String(v.clone()));
    }
    if let Some(reach) = process.reach {
        pod_labels.insert(label::REACH.to_owned(), Value::from(reach.as_str()));
    }
    let uid = numeric_user(process).unwrap_or(RUN_AS);
    let container = container(process, cx);
    let mut pod = json!({
        "automountServiceAccountToken": false,
        "enableServiceLinks": false,
        "terminationGracePeriodSeconds": process.termination_grace_seconds,
        "securityContext": {
            "runAsNonRoot": true,
            "runAsUser": uid,
            "runAsGroup": uid,
            "fsGroup": uid,
            "seccompProfile": { "type": "RuntimeDefault" },
        },
        "containers": [container],
        "volumes": [{ "name": "tmp", "emptyDir": {} }],
    });
    if !cx.node_selector.is_empty() {
        pod["nodeSelector"] = json!(cx.node_selector);
    }
    if !cx.tolerations.is_empty() {
        pod["tolerations"] = json!(cx.tolerations);
    }
    if !cx.pull_secrets.is_empty() {
        pod["imagePullSecrets"] = json!(
            cx.pull_secrets
                .iter()
                .map(|s| json!({ "name": s }))
                .collect::<Vec<_>>()
        );
    }
    // Always present (it changes nothing for one replica): a spread that came and went with the
    // replica count would make scaling roll the pods.
    pod["topologySpreadConstraints"] = json!([{
        "maxSkew": 1,
        "topologyKey": "kubernetes.io/hostname",
        "whenUnsatisfiable": "ScheduleAnyway",
        "labelSelector": { "matchLabels": selector },
    }]);
    let mut metadata = json!({
        "name": name,
        "namespace": cx.namespace,
        "labels": cx.labels(Some(&process.name)),
        "annotations": {
            annotation::SPEC_HASH: hashes.get(&process.name).cloned().unwrap_or_default(),
            annotation::TEMPLATE_HASH: template,
            annotation::IMAGE_DIGEST: process.image.digest,
        },
    });
    if let Some(release) = &cx.release {
        metadata["labels"][label::RELEASE] = json!(names::label_value(release));
    }
    // The replica count the workload asks for; with an autoscaler the cluster's own count moves
    // between its bounds and Ever One does not fight over the field (decision 13).
    metadata["annotations"][annotation::REPLICAS] = json!(process.replicas.to_string());
    let mut deployment = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": metadata,
        "spec": {
            "revisionHistoryLimit": 3,
            "progressDeadlineSeconds": 600,
            "selector": { "matchLabels": selector },
            "strategy": strategy(process),
            "template": {
                "metadata": {
                    "labels": pod_labels,
                    "annotations": {
                        annotation::TEMPLATE_HASH: template,
                        annotation::IMAGE_DIGEST: process.image.digest,
                    },
                },
                "spec": pod,
            },
        },
    });
    if process.autoscale.is_none() {
        deployment["spec"]["replicas"] = json!(process.replicas);
    }
    deployment
}

/// How a process's Deployment replaces its pods: one new replica ready before an old one goes,
/// or, for a singleton (spec 026 / H05 decision 14), the old one stopped before the new one
/// starts. A singleton runs one replica at most, so it never gets a disruption budget either
/// ([`crate::scaling::disruption_budget`]).
fn strategy(process: &Process) -> Value {
    if process.singleton {
        json!({ "type": "Recreate" })
    } else {
        json!({ "type": "RollingUpdate",
                "rollingUpdate": { "maxSurge": 1, "maxUnavailable": 0 } })
    }
}

fn service(process: &Process, cx: &Context) -> Option<Value> {
    let ports: Vec<Value> = process
        .ports
        .iter()
        .filter(|p| p.expose != Exposure::None)
        .map(|p| {
            json!({
                "name": p.name,
                "port": p.port,
                "targetPort": p.name,
                "protocol": match p.protocol { Protocol::Tcp => "TCP", Protocol::Udp => "UDP" },
            })
        })
        .collect();
    if ports.is_empty() {
        return None;
    }
    let mut selector = cx.selector();
    selector.insert(label::PROCESS.to_owned(), names::label_value(&process.name));
    Some(json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {
            "name": process_object_name(cx, &process.name),
            "namespace": cx.namespace,
            "labels": cx.labels(Some(&process.name)),
        },
        "spec": { "type": "ClusterIP", "selector": selector, "ports": ports },
    }))
}

/// Renders `workload` for `cx`.
///
/// # Errors
/// Every part the render cannot express, by name (nothing is dropped silently).
pub fn render(workload: &Workload, cx: &Context) -> Result<ObjectSet, Refusals> {
    let mut refused = refusals(workload, cx);
    let route_objects = match routes::render(workload, cx, &cx.route_api) {
        Ok(objects) => objects,
        Err(more) => {
            refused.extend(more);
            Vec::new()
        }
    };
    if !refused.is_empty() {
        return Err(refused);
    }
    let mut objects = Vec::new();
    let mut push = |body: Value| {
        // Every kind written here is in the kinds table: a miss is this crate's defect.
        if let Some(object) = Object::from_body(body) {
            objects.push(object);
        }
    };
    for process in &workload.processes {
        push(deployment(workload, process, cx));
        if let Some(service) = service(process, cx) {
            push(service);
        }
        if let Some(hpa) = scaling::autoscaler(process, cx) {
            push(hpa);
        }
        if let Some(pdb) = scaling::disruption_budget(process, cx) {
            push(pdb);
        }
    }
    for route in route_objects {
        push(route);
    }
    if workload.processes.iter().any(|p| p.reach.is_some()) {
        push(reach_policy(cx));
    }
    Ok(ObjectSet::new(objects))
}

/// The name of a workload's own `NetworkPolicy` (spec 089 / H68 decision 12).
#[must_use]
pub fn reach_policy_name(cx: &Context) -> String {
    names::child_name(&cx.resource_name(), "reach")
}

/// The policy of a workload's helpers only its app reaches (spec 089 / H68 decision 12), added
/// to the namespace's (policies add up): it selects the workload's pods labelled
/// `one.ever.co/reach`, which the namespace lets nothing into
/// ([`policy::reach_network_policy`]), lets in the workload's own pods and nothing else (no other
/// resource's pod, no route controller), and lets them out exactly as the namespace's policy lets
/// every other pod out.
#[must_use]
pub fn reach_policy(cx: &Context) -> Value {
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {
            "name": reach_policy_name(cx),
            "namespace": cx.namespace,
            "labels": cx.labels(None),
        },
        "spec": {
            "podSelector": {
                "matchLabels": cx.selector(),
                "matchExpressions": [{ "key": label::REACH, "operator": "Exists" }],
            },
            "policyTypes": ["Ingress", "Egress"],
            "ingress": [{ "from": [{ "podSelector": { "matchLabels": cx.selector() } }] }],
            "egress": policy::egress_rules(&cx.egress_allow),
        },
    })
}

/// The internal address of a process's port (what H09's references resolve to, decision 13).
#[must_use]
pub fn internal_address(cx: &Context, process: &str, port: u16) -> String {
    format!(
        "{}.{}.svc.cluster.local:{port}",
        process_object_name(cx, process),
        cx.namespace
    )
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::Workload;
    use serde_json::{Value, json};

    use super::{
        Context, Owner, Security, env_secret_object, env_secrets, namespace, process_object_name,
        render, with_env_secrets,
    };
    use crate::names::{annotation, label};

    fn owner() -> Owner {
        Owner {
            workspace: "ws_1".into(),
            project: "prj_1".into(),
            environment: "env_1".into(),
            resource: "res_01JABCDEFGHJKMNPQRSTVWXYZ0".into(),
            instance: None,
        }
    }

    fn workload(replicas: u32, setting: &str) -> Workload {
        serde_json::from_value(json!({ "processes": [{
            "name": "web",
            "image": { "registry": "registry.example", "repository": "shop",
                       "digest": format!("sha256:{}", "a".repeat(64)) },
            "env": [{ "name": "MODE", "value": setting }],
            "ports": [{ "name": "http", "port": 8080 }],
            "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } },
            "replicas": replicas,
        }] }))
        .unwrap()
    }

    fn deployment(set: &crate::objects::ObjectSet) -> Value {
        set.of_kind("Deployment").next().unwrap().body.clone()
    }

    /// Decision 11 on every pod: what PSA `restricted` asks for, and the platform's own rules.
    #[test]
    fn pods_follow_the_restricted_rules() {
        let cx = Context::new("ever-shop-prod", owner());
        let set = render(&workload(1, "a"), &cx).unwrap();
        let d = deployment(&set);
        let pod = &d["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["enableServiceLinks"], false);
        assert_eq!(pod["securityContext"]["runAsNonRoot"], true);
        assert_eq!(pod["securityContext"]["runAsUser"], 10001);
        assert_eq!(
            pod["securityContext"]["seccompProfile"]["type"],
            "RuntimeDefault"
        );
        let c = &pod["containers"][0];
        assert_eq!(c["securityContext"]["allowPrivilegeEscalation"], false);
        assert_eq!(c["securityContext"]["readOnlyRootFilesystem"], true);
        assert_eq!(c["securityContext"]["capabilities"]["drop"], json!(["ALL"]));
        assert_eq!(c["volumeMounts"][0]["mountPath"], "/tmp");
        assert_eq!(
            c["image"],
            format!("registry.example/shop@sha256:{}", "a".repeat(64))
        );
        assert_eq!(c["imagePullPolicy"], "IfNotPresent");
        assert_eq!(c["readinessProbe"]["httpGet"]["path"], "/ready");
        assert_eq!(d["spec"]["strategy"]["rollingUpdate"]["maxUnavailable"], 0);
        assert_eq!(
            pod["topologySpreadConstraints"][0]["whenUnsatisfiable"], "ScheduleAnyway",
            "replicas spread over nodes where they can"
        );
        let ns = namespace("ever-shop-prod", &owner(), Security::Restricted);
        assert_eq!(
            ns["metadata"]["labels"]["pod-security.kubernetes.io/enforce"],
            "restricted"
        );
    }

    /// Spec 026 / H05 decision 14: a singleton's Deployment recreates (the replica stops before
    /// the new one starts) and has no disruption budget; any other process rolls (the control).
    #[test]
    fn a_singleton_is_recreated_and_any_other_process_rolls() {
        let cx = Context::new("ever-shop-prod", owner());
        let rolling = deployment(&render(&workload(1, "a"), &cx).unwrap());
        assert_eq!(rolling["spec"]["strategy"]["type"], "RollingUpdate");
        assert_eq!(rolling["spec"]["strategy"]["rollingUpdate"]["maxSurge"], 1);

        let mut single = workload(1, "a");
        single.processes[0].singleton = true;
        let set = render(&single, &cx).unwrap();
        let d = deployment(&set);
        assert_eq!(d["spec"]["strategy"], json!({ "type": "Recreate" }));
        assert_eq!(d["spec"]["replicas"], 1);
        assert!(set.of_kind("PodDisruptionBudget").next().is_none());
        // The pods run the same; the template hash covers `singleton`, so turning it on is a
        // definition change, replaced (stop-first) like any other.
        assert_eq!(
            d["spec"]["template"]["spec"], rolling["spec"]["template"]["spec"],
            "the pods are the same; only how they are replaced differs"
        );
    }

    /// Scaling changes the Deployment, never its pod template: no pod restarts. Any other change
    /// changes the template (the control).
    #[test]
    fn only_a_definition_change_rolls_the_pods() {
        let cx = Context::new("ns", owner());
        let one = deployment(&render(&workload(1, "a"), &cx).unwrap());
        let three = deployment(&render(&workload(3, "a"), &cx).unwrap());
        assert_eq!(one["spec"]["template"], three["spec"]["template"]);
        assert_ne!(
            one["metadata"]["annotations"][annotation::SPEC_HASH],
            three["metadata"]["annotations"][annotation::SPEC_HASH]
        );
        assert_eq!(
            one["metadata"]["annotations"][annotation::TEMPLATE_HASH],
            three["metadata"]["annotations"][annotation::TEMPLATE_HASH]
        );
        let other = deployment(&render(&workload(1, "b"), &cx).unwrap());
        assert_ne!(one["spec"]["template"], other["spec"]["template"]);
    }

    #[test]
    fn labels_select_one_resource_and_never_a_release() {
        let mut cx = Context::new("ns", owner());
        cx.release = Some("rel_1".into());
        let set = render(&workload(1, "a"), &cx).unwrap();
        let d = deployment(&set);
        assert_eq!(d["metadata"]["labels"][label::RELEASE], "rel_1");
        assert!(
            d["spec"]["template"]["metadata"]["labels"]
                .get(label::RELEASE)
                .is_none(),
            "a new release must not restart an unchanged process"
        );
        let selector = &d["spec"]["selector"]["matchLabels"];
        assert_eq!(selector[label::RESOURCE], "res_01JABCDEFGHJKMNPQRSTVWXYZ0");
        assert_eq!(selector[label::PROCESS], "web");
        let service = set
            .find("Service", &process_object_name(&cx, "web"))
            .unwrap();
        assert_eq!(service.body["spec"]["selector"], *selector);
        assert_eq!(
            cx.selector_query(),
            "one.ever.co/resource=res_01JABCDEFGHJKMNPQRSTVWXYZ0"
        );
    }

    #[test]
    fn what_cannot_be_expressed_is_refused_by_name() {
        let cx = Context::new("ns", owner());
        let mut w = workload(1, "a");
        w.processes[0].env.push(
            serde_json::from_value(json!({ "name": "KEY", "secret_ref": { "name": "api" } }))
                .unwrap(),
        );
        w.routes.push(
            serde_json::from_value(json!({ "name": "web", "process": "web", "port": "http" }))
                .unwrap(),
        );
        let refused = render(&w, &cx).unwrap_err();
        assert!(
            refused.iter().any(|r| r.starts_with("routes/web:")),
            "{refused:?}"
        );
        assert!(refused.iter().any(|r| r.contains("env/KEY")), "{refused:?}");
        // The control: a resolved secret is referenced, never inlined.
        let mut cx = Context::new("ns", owner());
        cx.secret_env.insert(
            "web".into(),
            [("KEY".to_owned(), "res-web-env-1".to_owned())].into(),
        );
        w.routes.clear();
        let d = deployment(&render(&w, &cx).unwrap());
        let env = d["spec"]["template"]["spec"]["containers"][0]["env"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            env.iter()
                .any(|e| e["valueFrom"]["secretKeyRef"]["name"] == "res-web-env-1")
        );
    }

    /// Decision 14: a process's secret values live in a Secret named from its references alone
    /// (the same name in a plan, an apply and a checkup), immutable only when every piece is pinned
    /// to a version; a reference by name is refused by variable; the render then references it
    /// and the Secret holds the values as `stringData` with the resource's labels.
    #[test]
    fn secret_values_live_in_a_secret_named_from_their_references() {
        use ever_one_deploy_api::workload::{EnvVar, SecretAddress, SecretPiece, SecretRef};

        let reference = |version: Option<&str>| SecretRef {
            name: "TOKEN".to_owned(),
            pinned: vec![SecretPiece::Secret(SecretAddress {
                backend: "ever".to_owned(),
                address: "ws/var_1/_/TOKEN".to_owned(),
                version: version.map(str::to_owned),
            })],
        };
        let with = |r: SecretRef| {
            let mut w: Workload = serde_json::from_value(json!({
                "processes": [{ "name": "web", "image": { "registry": "r.example", "repository": "app",
                    "digest": format!("sha256:{}", "a".repeat(64)) } }] })).unwrap();
            w.processes[0].env.push(EnvVar {
                name: "TOKEN".to_owned(),
                value: None,
                secret_ref: Some(r),
                resource_ref: None,
            });
            w
        };
        let cx = Context::new("ns", owner());
        let pinned = env_secrets(&with(reference(Some("3"))), &cx).unwrap();
        assert_eq!(pinned.len(), 1);
        assert!(pinned[0].pinned);
        assert!(pinned[0].name.contains("-web-env-"), "{}", pinned[0].name);
        assert_eq!(
            env_secrets(&with(reference(Some("3"))), &cx).unwrap(),
            pinned,
            "the same name every time"
        );
        let current = env_secrets(&with(reference(None)), &cx).unwrap();
        assert!(!current[0].pinned, "a current value can change");
        assert_ne!(
            current[0].name, pinned[0].name,
            "other references, another Secret"
        );
        let by_name = SecretRef {
            name: "TOKEN".to_owned(),
            pinned: Vec::new(),
        };
        let refused = env_secrets(&with(by_name), &cx).unwrap_err();
        assert!(refused[0].contains("env/TOKEN"), "{refused:?}");

        let w = with(reference(Some("3")));
        let d = deployment(&render(&w, &with_env_secrets(&cx, &pinned)).unwrap());
        let env = &d["spec"]["template"]["spec"]["containers"][0]["env"][0];
        assert_eq!(
            env["valueFrom"]["secretKeyRef"]["name"],
            pinned[0].name.as_str()
        );
        let values = [("TOKEN".to_owned(), "planted".to_owned())].into();
        let secret = env_secret_object(&cx, &pinned[0], &values);
        assert_eq!(secret["immutable"], true);
        assert_eq!(secret["stringData"]["TOKEN"], "planted");
        assert_eq!(secret["metadata"]["namespace"], "ns");
        assert!(
            secret["metadata"]["labels"]
                .as_object()
                .is_some_and(|l| !l.is_empty())
        );
        assert!(
            env_secret_object(&cx, &current[0], &values)
                .get("immutable")
                .is_none()
        );
    }
}
