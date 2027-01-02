//! The `kubernetes` workload target, apply mode (spec 028 / H07 decisions 20–26): the H03
//! contract carried out with server-side apply on an attached cluster.
//!
//! - **plan** renders the workload (a part the render cannot express is refused by name) and
//!   compares it with the observation (H03's `Plan::diff`). It never writes.
//! - **apply** reconciles: the namespace and its policy objects, then the render's objects in
//!   apply order, then the deletion of this resource's objects the render no longer has. One key,
//!   one effect: the keys applied are kept in the resource's journal (a `ConfigMap` in its
//!   namespace that no destroy removes), so a replayed or late key changes nothing.
//! - **observe** reads the resource's Deployments, their `ReplicaSet`s and pods: which definition
//!   each replica runs (the hashes the render put on them), how many of the new definition are
//!   ready, what still serves of the old one, restarts and the last exit, a crash loop.
//! - **logs** reads pod logs (bounded), **metrics** the metrics API, **destroy** deletes the
//!   resource's objects, **export** gives back the applied workload and its objects.
//!
//! The adapter holds no database: it reaches a cluster through a [`Connector`] (the plugin's
//! reads the attached cluster's row; the conformance suite's reads the kube-sandbox).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    Applied, Artifact, ArtifactContent, ArtifactKind, Capabilities, Condition, ExecInput, ExecMode,
    ExecOutput, ExecPeer, ExecRequest, ExecSession, ExitInfo, ExportArtifacts, HttpRequest,
    HttpResponse, IdempotencyKey, LogLine, LogOutput, LogQuery, LogStream, MetricPoint,
    MetricSeries, MetricsQuery, Observed, PartObserved, Plan, PlanAction, PreviousDefinition,
    ProcessObserved, ProcessState, Series, Subject, TargetCx, TargetError, TargetKind, TargetRow,
    WorkloadTarget, conformance,
};
use ever_one_k8s_apply::stream::{ExecStream, Frame as StreamFrame};
use ever_one_k8s_apply::{Client, KubeError, encode_query};
use ever_one_k8s_render::names::{self, annotation, label};
use ever_one_k8s_render::objects::{KINDS, ObjectSet, collection_path, kind_info};
use ever_one_k8s_render::routes::RouteApi;
use ever_one_k8s_render::tls::{self, Tls};
use ever_one_k8s_render::{policy, standard};
use serde_json::{Value, json};

/// The most keys a resource's journal keeps (H03: a used key stays a replay however many
/// others came since; the fake keeps 4,096, a `ConfigMap` holds this many comfortably).
pub const JOURNAL_KEYS: usize = 1_000;

/// The most bytes of one pod's log read at once.
const LOG_BYTES: u32 = 2 * 1024 * 1024;

/// The most bytes of a process's answer to [`WorkloadTarget::http_call`] (a smoke check's).
const HTTP_CALL_BYTES: usize = 4 * 1024 * 1024;

/// How a cluster's own settings shape what is rendered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterSettings {
    /// The namespaces a person prepared (`precreated` scope); empty: Ever One creates one per
    /// project environment.
    pub precreated: Vec<String>,
    /// Where workloads may run.
    pub node_selector: BTreeMap<String, String>,
    /// The taints workloads tolerate.
    pub tolerations: Vec<Value>,
    /// Address ranges workloads may reach besides the internet.
    pub egress_allow: Vec<String>,
    /// The namespaces traffic into workloads comes from (the route controller's).
    pub ingress_namespaces: Vec<String>,
    /// Render the namespace's `LimitRange`.
    pub limit_range: bool,
    /// Keep the namespace's `ResourceQuota` (decision 12).
    pub quota: bool,
    /// How the cluster publishes routes.
    pub route_api: RouteApi,
    /// How the cluster's routes get TLS.
    pub tls: Tls,
}

/// A connection to one target's cluster.
pub struct Connected {
    /// The API client.
    pub client: Client,
    /// The cluster's settings.
    pub settings: ClusterSettings,
}

/// How the adapter reaches a target's cluster.
#[async_trait]
pub trait Connector: Send + Sync {
    /// The connection to `target`'s cluster.
    ///
    /// # Errors
    /// [`TargetError::Unreachable`] when the cluster cannot be reached now;
    /// [`TargetError::Invalid`] for a target that is no attached cluster.
    async fn connect(&self, target: &TargetRow) -> Result<Connected, TargetError>;

    /// The namespaces a person prepared on `target`'s cluster (`precreated` scope; empty: one per
    /// project environment), as stored: no call to the cluster, whatever its state (spec 035 /
    /// H14). `None` for a target that is no attached cluster.
    ///
    /// # Errors
    /// Storage failures.
    async fn prepared(&self, target: &TargetRow) -> Result<Option<Vec<String>>, TargetError> {
        match self.connect(target).await {
            Ok(connected) => Ok(Some(connected.settings.precreated)),
            Err(TargetError::Invalid(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// The adapter.
pub struct KubernetesTarget {
    connector: Arc<dyn Connector>,
    /// Where a release's secret values are read just in time (decision 14).
    config: ever_one_secrets_api::config::ConfigResolver,
}

impl KubernetesTarget {
    /// An adapter reaching clusters through `connector`, reading no secret value: a workload with
    /// secret references fails to apply until [`Self::with_config`] gives it the resolver.
    #[must_use]
    pub fn new(connector: Arc<dyn Connector>) -> Self {
        Self {
            connector,
            config: ever_one_secrets_api::config::ConfigResolver::default(),
        }
    }

    /// The adapter reading secret values through `config` (decision 14).
    #[must_use]
    pub fn with_config(mut self, config: ever_one_secrets_api::config::ConfigResolver) -> Self {
        self.config = config;
        self
    }
}

/// A cluster's refusal, typed for the caller (H03 decision 3).
pub(crate) fn target_error(e: &KubeError) -> TargetError {
    match e.status().map(|s| s.as_u16()) {
        None => TargetError::Unreachable(e.to_string()),
        Some(409 | 429) => TargetError::Transient(e.to_string()),
        Some(code) if code >= 500 => TargetError::Transient(e.to_string()),
        Some(_) => TargetError::Invalid(e.to_string()),
    }
}

fn kube<T>(r: Result<T, KubeError>) -> Result<T, TargetError> {
    r.map_err(|e| target_error(&e))
}

/// One subject's place on a cluster.
struct Place {
    client: Client,
    settings: ClusterSettings,
    cx: standard::Context,
    managed: bool,
}

pub(crate) fn owner(subject: &Subject) -> standard::Owner {
    standard::Owner {
        workspace: subject.workspace.to_string(),
        project: subject.project.clone(),
        environment: subject.environment.clone(),
        resource: subject.resource.clone(),
        instance: subject.instance.clone(),
    }
}

/// The namespace `subject` runs in on a cluster with `settings`, and whether Ever One manages it:
/// one per project environment (decision 10), or the one a person prepared.
fn namespace_for(
    settings: &ClusterSettings,
    subject: &Subject,
) -> Result<(String, bool), TargetError> {
    match settings.precreated.as_slice() {
        [] => Ok((
            names::namespace_name(
                &subject.project,
                &subject.environment,
                subject.instance.as_deref(),
                None,
            ),
            true,
        )),
        [one] => Ok((one.clone(), false)),
        _ => Err(TargetError::Invalid(
            "the cluster has several prepared namespaces; naming one in a placement is not in this build yet".into(),
        )),
    }
}

impl KubernetesTarget {
    /// The API server's addresses of the cluster `target` (spec 035 / H14): what a
    /// `GitOps` target's observer cluster says, for the policy of an operator's instances.
    pub(crate) async fn api_server(
        &self,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Vec<(String, u16)>, TargetError> {
        let place = self.place(target, subject).await?;
        api_server_addresses(&place).await
    }

    async fn place(&self, target: &TargetRow, subject: &Subject) -> Result<Place, TargetError> {
        let connected = self.connector.connect(target).await?;
        let (namespace, managed) = namespace_for(&connected.settings, subject)?;
        let mut cx = standard::Context::new(namespace, owner(subject));
        cx.node_selector = connected.settings.node_selector.clone();
        cx.tolerations.clone_from(&connected.settings.tolerations);
        cx.route_api = connected.settings.route_api.clone();
        cx.tls = connected.settings.tls.clone();
        // A helper's own policy lets it out as the namespace's lets every pod out (spec 089 /
        // H68 decision 12).
        cx.egress_allow.clone_from(&connected.settings.egress_allow);
        Ok(Place {
            client: connected.client,
            settings: connected.settings,
            cx,
            managed,
        })
    }
}

// ── the journal ──────────────────────────────────────────────────────────────────────────────

/// The label a journal carries: the resource it is the journal of.
const JOURNAL_LABEL: &str = "one.ever.co/journal-of";

/// A resource's journal: the keys applied and destroyed, the workload last applied, and the
/// inventory (decision 23): every object an apply wrote for it.
#[derive(Clone)]
struct Journal {
    keys: Vec<String>,
    workload: Option<String>,
    /// `None` for a journal written before inventories (its objects are found by label once).
    inventory: Option<BTreeSet<Entry>>,
    /// The env Secrets of the last [`ENV_SECRET_RELEASES`] applies, newest last: a rollback reads
    /// what its release read (decision 14), so prune keeps them.
    env_secrets: Vec<Vec<String>>,
}

/// How many applies' env Secrets stay for a rollback (decision 14).
const ENV_SECRET_RELEASES: usize = 3;

/// One object of a resource's inventory, in the resource's namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    api_version: String,
    kind: String,
    name: String,
}

impl Entry {
    fn of(object: &ever_one_k8s_render::objects::Object) -> Self {
        Self {
            api_version: object.info.api_version.to_owned(),
            kind: object.info.kind.to_owned(),
            name: object.name.clone(),
        }
    }

    /// One line of the journal: `apiVersion kind name`.
    fn line(&self) -> String {
        format!("{} {} {}", self.api_version, self.kind, self.name)
    }

    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split(' ');
        let (api_version, kind, name) = (parts.next()?, parts.next()?, parts.next()?);
        (parts.next().is_none() && !name.is_empty()).then(|| Self {
            api_version: api_version.to_owned(),
            kind: kind.to_owned(),
            name: name.to_owned(),
        })
    }

    /// The object's path in `namespace`, when its kind is one this crate knows.
    fn path(&self, namespace: &str) -> Option<String> {
        let info = KINDS
            .iter()
            .find(|k| k.api_version == self.api_version && k.kind == self.kind)?;
        Some(format!(
            "{}/{}",
            collection_path(info, Some(namespace)),
            self.name
        ))
    }
}

fn inventory_lines(inventory: &BTreeSet<Entry>) -> String {
    inventory
        .iter()
        .map(Entry::line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_inventory(text: &str) -> BTreeSet<Entry> {
    text.lines().filter_map(Entry::parse).collect()
}

fn journal_name(cx: &standard::Context) -> String {
    match &cx.owner.instance {
        Some(instance) => names::child_name(&cx.resource_name(), &format!("keys-{instance}")),
        None => names::child_name(&cx.resource_name(), "keys"),
    }
}

fn journal_path(cx: &standard::Context) -> String {
    format!(
        "/api/v1/namespaces/{}/configmaps/{}",
        cx.namespace,
        journal_name(cx)
    )
}

async fn read_journal(place: &Place) -> Result<Journal, TargetError> {
    let found = kube(place.client.get(&journal_path(&place.cx)).await)?;
    let data = found.as_ref().map_or(Value::Null, |cm| cm["data"].clone());
    Ok(Journal {
        keys: data["keys"]
            .as_str()
            .map(|k| k.lines().map(str::to_owned).collect())
            .unwrap_or_default(),
        workload: data["workload"]
            .as_str()
            .filter(|w| !w.is_empty())
            .map(str::to_owned),
        // A resource with no journal yet starts with an empty inventory; a journal written before
        // inventories has none.
        inventory: if found.is_none() {
            Some(BTreeSet::new())
        } else {
            data["inventory"].as_str().map(parse_inventory)
        },
        env_secrets: data["env_secrets"]
            .as_str()
            .map(|lines| {
                lines
                    .lines()
                    .map(|l| {
                        l.split(',')
                            .filter(|n| !n.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Writes the journal; `key` is recorded as used when given (an apply's first write, before
/// its objects, records only the inventory it is about to write).
async fn write_journal(
    place: &Place,
    subject: &Subject,
    mut journal: Journal,
    key: Option<&IdempotencyKey>,
) -> Result<(), TargetError> {
    if let Some(key) = key {
        journal.keys.push(key.as_str().to_owned());
    }
    let excess = journal.keys.len().saturating_sub(JOURNAL_KEYS);
    journal.keys.drain(..excess);
    // The journal carries no `one.ever.co/resource` label: removing the resource's objects
    // never removes it.
    let body = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {
            "name": journal_name(&place.cx),
            "namespace": place.cx.namespace,
            "labels": {
                label::MANAGED_BY: names::MANAGED_BY,
                JOURNAL_LABEL: names::label_value(&place.cx.owner.resource),
            },
        },
        "data": {
            "keys": journal.keys.join("\n"),
            "workload": journal.workload.unwrap_or_default(),
            // Whose workload it is: what the drift checkup renders it for.
            "subject": serde_json::to_string(subject).unwrap_or_default(),
        },
    });
    let mut body = body;
    if let Some(inventory) = &journal.inventory {
        body["data"]["inventory"] = json!(inventory_lines(inventory));
    }
    if !journal.env_secrets.is_empty() {
        body["data"]["env_secrets"] = json!(
            journal
                .env_secrets
                .iter()
                .map(|group| group.join(","))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    kube(place.client.apply(&journal_path(&place.cx), &body).await)
}

// ── apply ────────────────────────────────────────────────────────────────────────────────────

/// The kinds a resource's own objects are of (what prune and destroy look through).
const RESOURCE_KINDS: &[(&str, &str)] = &[
    ("apps/v1", "Deployment"),
    ("v1", "Service"),
    ("autoscaling/v2", "HorizontalPodAutoscaler"),
    ("policy/v1", "PodDisruptionBudget"),
    ("networking.k8s.io/v1", "Ingress"),
    ("gateway.networking.k8s.io/v1", "HTTPRoute"),
];

async fn ensure_namespace(place: &Place) -> Result<(), TargetError> {
    if !place.managed {
        return Ok(());
    }
    let ns = &place.cx.namespace;
    let namespace = standard::namespace(ns, &place.cx.owner, place.cx.security);
    kube(
        place
            .client
            .apply(&format!("/api/v1/namespaces/{ns}"), &namespace)
            .await,
    )?;
    for np in policy::network_policies(
        ns,
        &place.settings.ingress_namespaces,
        &place.settings.egress_allow,
    ) {
        let name = np["metadata"]["name"].as_str().unwrap_or_default();
        kube(
            place
                .client
                .apply(
                    &format!("/apis/networking.k8s.io/v1/namespaces/{ns}/networkpolicies/{name}"),
                    &np,
                )
                .await,
        )?;
    }
    if place.settings.limit_range {
        kube(
            place
                .client
                .apply(
                    &format!(
                        "/api/v1/namespaces/{ns}/limitranges/{}",
                        policy::LIMIT_RANGE
                    ),
                    &policy::limit_range(ns),
                )
                .await,
        )?;
    }
    Ok(())
}

/// Sizes the namespace's `ResourceQuota` from every Ever One workload in it (decision 12):
/// what runs there now, with this resource counted at the larger of what runs and `next` (its
/// rendered objects; `None` once it is destroyed), so a rolling update from bigger pods to
/// smaller ones is never refused by the quota it shrinks. A cluster with the quota switched off
/// has none: one Ever One wrote before is removed.
async fn ensure_quota(place: &Place, next: Option<&ObjectSet>) -> Result<(), TargetError> {
    if !place.managed {
        return Ok(());
    }
    let ns = &place.cx.namespace;
    let path = format!(
        "/api/v1/namespaces/{ns}/resourcequotas/{}",
        policy::RESOURCE_QUOTA
    );
    if !place.settings.quota {
        kube(place.client.delete(&path).await)?;
        return Ok(());
    }
    let ours = format!("labelSelector={}={}", label::MANAGED_BY, names::MANAGED_BY);
    let all = |kind_path: String| {
        let ours = ours.clone();
        async move {
            Ok::<_, TargetError>(kube(place.client.list(&kind_path, &ours, 2000).await)?.items)
        }
    };
    let this = names::label_value(&place.cx.owner.resource);
    let is_this = |o: &Value| o["metadata"]["labels"][label::RESOURCE].as_str() == Some(&this);
    let deployments = all(format!("/apis/apps/v1/namespaces/{ns}/deployments")).await?;
    let autoscalers = all(format!(
        "/apis/autoscaling/v2/namespaces/{ns}/horizontalpodautoscalers"
    ))
    .await?;
    // Every claim counts, whoever made it: the quota must not refuse what is already there.
    let claims = kube(
        place
            .client
            .list(
                &format!("/api/v1/namespaces/{ns}/persistentvolumeclaims"),
                "",
                2000,
            )
            .await,
    )?
    .items;
    // Spec 035 / H14: every `Cluster` an operator runs here for One counts its instances and
    // its claims (One's quota never refuses One's own claim, nor another resource's pods); the
    // claims a counted `Cluster` already made count as its own, not twice.
    let operator = clusters_here(place, &ours, &is_this, next).await;
    let clusters = policy::operator_clusters(&operator);
    let claims: Vec<Value> = claims
        .into_iter()
        .filter(|c| !policy::of_operator_cluster(c, &clusters))
        .collect();
    let (others, now): (Vec<Value>, Vec<Value>) =
        deployments.into_iter().partition(|d| !is_this(d));
    let mut totals = policy::quota_totals(&others, &autoscalers, &claims);
    totals.add(&policy::operator_totals(&clusters));
    let running = policy::quota_totals(&now, &autoscalers, &[]);
    let rendered = next.map_or_else(policy::QuotaTotals::default, |objects| {
        let deployments: Vec<Value> = objects
            .of_kind("Deployment")
            .map(|o| o.body.clone())
            .collect();
        let autoscalers: Vec<Value> = objects
            .of_kind("HorizontalPodAutoscaler")
            .map(|o| o.body.clone())
            .collect();
        policy::quota_totals(&deployments, &autoscalers, &[])
    });
    let (keep_running, keep_rendered) = if next.is_some() {
        (running, rendered)
    } else {
        (
            policy::QuotaTotals::default(),
            policy::QuotaTotals::default(),
        )
    };
    totals.cpu_millis += keep_running.cpu_millis.max(keep_rendered.cpu_millis);
    totals.memory_bytes += keep_running.memory_bytes.max(keep_rendered.memory_bytes);
    totals.pods += keep_running.pods.max(keep_rendered.pods);
    kube(
        place
            .client
            .apply(
                &path,
                &policy::resource_quota(ns, &totals, place.settings.limit_range),
            )
            .await,
    )?;
    Ok(())
}

/// Spec 035 / H14: the `Cluster`s an operator runs in the place's namespace for One, as its
/// quota counts them: the other resources' as listed (a list leaves out each item's kind, which
/// is put back), and this one's from `next`, about to be applied. A cluster without the operator
/// (no such kind to list) has none.
async fn clusters_here(
    place: &Place,
    ours: &str,
    is_this: &(dyn Fn(&Value) -> bool + Sync),
    next: Option<&ObjectSet>,
) -> Vec<Value> {
    let ns = &place.cx.namespace;
    let listed = kube(
        place
            .client
            .list(
                &format!("/apis/postgresql.cnpg.io/v1/namespaces/{ns}/clusters"),
                ours,
                2000,
            )
            .await,
    )
    .map(|l| l.items)
    .unwrap_or_default();
    listed
        .into_iter()
        .filter(|c| !is_this(c))
        .map(|mut c| {
            c["apiVersion"] = json!("postgresql.cnpg.io/v1");
            c["kind"] = json!("Cluster");
            c
        })
        .chain(
            next.into_iter()
                .flat_map(|objects| objects.of_kind("Cluster").map(|o| o.body.clone())),
        )
        .collect()
}

/// Spec 035 / H14: in a namespace the team prepared, its quotas are the team's. An operator's
/// `Cluster` that would not fit them is refused at plan, naming what it needs, rather than left
/// waiting on a claim the quota refuses. A `Cluster` whose claims are there already runs and is
/// not checked again; quotas One cannot read are not checked.
async fn quota_room(place: &Place, objects: &ObjectSet) -> Result<(), TargetError> {
    if place.managed {
        return Ok(());
    }
    let bodies: Vec<Value> = objects.of_kind("Cluster").map(|o| o.body.clone()).collect();
    let clusters = policy::operator_clusters(&bodies);
    if clusters.is_empty() {
        return Ok(());
    }
    let ns = &place.cx.namespace;
    let list = |kind: &str| {
        let path = format!("/api/v1/namespaces/{ns}/{kind}");
        async move { kube(place.client.list(&path, "", 2000).await).map(|l| l.items) }
    };
    let Ok(claims) = list("persistentvolumeclaims").await else {
        return Ok(());
    };
    let fresh: Vec<&Value> = clusters
        .into_iter()
        .filter(|c| {
            !claims
                .iter()
                .any(|claim| policy::of_operator_cluster(claim, &[*c]))
        })
        .collect();
    if fresh.is_empty() {
        return Ok(());
    }
    let Ok(quotas) = list("resourcequotas").await else {
        return Ok(());
    };
    let needs = policy::operator_totals(&fresh);
    let short: Vec<String> = quotas
        .iter()
        .flat_map(|quota| {
            let name = quota["metadata"]["name"].as_str().unwrap_or("?").to_owned();
            policy::quota_shortfall(quota, &needs)
                .into_iter()
                .map(move |line| format!("`{name}` {line}"))
        })
        .collect();
    if short.is_empty() {
        Ok(())
    } else {
        Err(TargetError::Invalid(format!(
            "quota_too_small: the quota of the namespace `{ns}` cannot hold the database: {}; raise it, or place the database where it fits (spec 035 / H14)",
            short.join("; ")
        )))
    }
}

/// Writes the namespace's ACME issuer when the cluster issues through one and `objects` hold
/// an Ingress with a certificate (a namespace without such a route registers no ACME account).
async fn ensure_issuer(place: &Place, objects: &ObjectSet) -> Result<(), TargetError> {
    let (Tls::NamespaceAcme(acme), RouteApi::Ingress { class, .. }) =
        (&place.cx.tls, &place.cx.route_api)
    else {
        return Ok(());
    };
    if !objects
        .of_kind("Ingress")
        .any(|o| o.body["spec"]["tls"].is_array())
    {
        return Ok(());
    }
    let ns = &place.cx.namespace;
    kube(
        place
            .client
            .apply(
                &format!(
                    "/apis/cert-manager.io/v1/namespaces/{ns}/issuers/{}",
                    tls::ACME_ISSUER
                ),
                &tls::acme_issuer(ns, acme, class.as_deref()),
            )
            .await,
    )
}

/// Deletes the certificate Secrets cert-manager issued for an Ingress that is being deleted
/// (cert-manager removes the `Certificate` with its Ingress, not the Secret).
async fn delete_issued_secrets(place: &Place, ingress: &Value) -> Result<(), TargetError> {
    let ns = &place.cx.namespace;
    for secret in ingress["spec"]["tls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["secretName"].as_str())
    {
        let path = format!("/api/v1/namespaces/{ns}/secrets/{secret}");
        let issued = kube(place.client.get(&path).await)?.is_some_and(|found| {
            found["metadata"]["annotations"][tls::CERTIFICATE_NAME_ANNOTATION].is_string()
        });
        if issued {
            kube(place.client.delete(&path).await)?;
        }
    }
    Ok(())
}

/// Deletes one object of the resource (with the certificate Secrets cert-manager issued for an
/// Ingress); a missing one is fine.
async fn delete_object(place: &Place, path: &str, kind: &str) -> Result<(), TargetError> {
    if kind == "Ingress"
        && let Some(found) = kube(place.client.get(path).await)?
    {
        kube(place.client.delete(path).await)?;
        return delete_issued_secrets(place, &found).await;
    }
    kube(place.client.delete(path).await)
}

/// Deletes what the resource's inventory holds and `keep` does not (decision 23): never a
/// `PersistentVolumeClaim` (only H13's delete program removes one). A journal written before
/// inventories has none: then the resource's labelled objects of `RESOURCE_KINDS` are pruned,
/// once. Answers how many objects were deleted.
async fn prune(
    place: &Place,
    keep: &BTreeSet<Entry>,
    inventory: Option<&BTreeSet<Entry>>,
) -> Result<usize, TargetError> {
    let ns = &place.cx.namespace;
    let Some(inventory) = inventory else {
        return prune_by_label(place, keep).await;
    };
    let mut deleted = 0;
    for entry in inventory.difference(keep) {
        if entry.kind == "PersistentVolumeClaim" {
            continue;
        }
        let Some(path) = entry.path(ns) else {
            continue;
        };
        delete_object(place, &path, &entry.kind).await?;
        deleted += 1;
    }
    Ok(deleted)
}

/// The prune of a journal without an inventory: the resource's labelled objects of
/// `RESOURCE_KINDS` that `keep` does not name.
async fn prune_by_label(place: &Place, keep: &BTreeSet<Entry>) -> Result<usize, TargetError> {
    let mut deleted = 0;
    for (api, kind) in RESOURCE_KINDS {
        let Some(info) = KINDS
            .iter()
            .find(|k| k.api_version == *api && k.kind == *kind)
        else {
            continue;
        };
        let path = collection_path(info, Some(&place.cx.namespace));
        let listed = kube(
            place
                .client
                .list(
                    &path,
                    &format!("labelSelector={}", place.cx.selector_query()),
                    1000,
                )
                .await,
        )?;
        for item in listed.items {
            let name = item["metadata"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let entry = Entry {
                api_version: (*api).to_owned(),
                kind: (*kind).to_owned(),
                name: name.clone(),
            };
            if !keep.contains(&entry) {
                delete_object(place, &format!("{path}/{name}"), kind).await?;
                deleted += 1;
            }
        }
    }
    Ok(deleted)
}

/// The render of `workload`, its processes' secret values referenced from their env Secrets
/// (decision 14): every mode names them alike from the references, and only an apply writes them.
fn render(workload: &Workload, cx: &standard::Context) -> Result<ObjectSet, TargetError> {
    let refused = |refused: Vec<String>| TargetError::Invalid(refused.join("; "));
    // Spec 035 / H14 decision 11: a workload an operator runs is its objects, not its processes;
    // its Secrets are filled and applied by an apply only.
    if !workload.cluster_objects.is_empty() {
        return standard::operator(workload, cx)
            .map(|(objects, _)| objects)
            .map_err(refused);
    }
    let secrets = standard::env_secrets(workload, cx).map_err(refused)?;
    standard::render(workload, &standard::with_env_secrets(cx, &secrets)).map_err(refused)
}

/// The value of `reference`, read just in time, or why the apply fails (by `at`, never a value).
pub(crate) async fn read_value(
    config: &ever_one_secrets_api::config::ConfigResolver,
    subject: &Subject,
    reference: &ever_one_deploy_api::workload::SecretRef,
    at: &str,
) -> Result<String, TargetError> {
    let at = format!("{at} (`{}`)", reference.name);
    config
        .materialize(subject.workspace, &reference.pinned)
        .await
        .map(|v| v.expose().to_owned())
        .map_err(|e| match e {
            ever_one_core::OneError::NotConfigured(_)
            | ever_one_core::OneError::NotFound(_)
            | ever_one_core::OneError::Forbidden(_)
            | ever_one_core::OneError::Invalid(_) => {
                TargetError::Invalid(format!("{at}: the secret value does not resolve"))
            }
            _ => TargetError::Transient(format!("{at}: the secret value could not be read now")),
        })
}

/// The API server's addresses as the cluster's pods reach it (the `kubernetes` `EndpointSlice` in
/// `default`): what an operator's instances must reach (spec 035 / H14).
async fn api_server_addresses(place: &Place) -> Result<Vec<(String, u16)>, TargetError> {
    let slice = kube(
        place
            .client
            .get("/apis/discovery.k8s.io/v1/namespaces/default/endpointslices/kubernetes")
            .await,
    )
    .map_err(|e| {
        TargetError::Invalid(format!(
            "the API server's address could not be read ({e}): Ever One's cluster role needs `get` on the `kubernetes` EndpointSlice; apply its current RBAC"
        ))
    })?
    .ok_or_else(|| {
        TargetError::Invalid("the cluster has no `kubernetes` EndpointSlice in `default`".into())
    })?;
    let ports: Vec<u16> = slice["ports"]
        .as_array()
        .map(|p| {
            p.iter()
                .filter_map(|p| p["port"].as_u64().and_then(|n| u16::try_from(n).ok()))
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for endpoint in slice["endpoints"].as_array().into_iter().flatten() {
        for address in endpoint["addresses"].as_array().into_iter().flatten() {
            if let Some(address) = address.as_str() {
                out.extend(ports.iter().map(|port| (address.to_owned(), *port)));
            }
        }
    }
    if out.is_empty() {
        return Err(TargetError::Invalid(
            "the `kubernetes` EndpointSlice names no address".into(),
        ));
    }
    Ok(out)
}

/// The operator's `Secret`s of `workload` with their keys filled from their references, read
/// just in time (spec 035 / H14 decision 11).
async fn operator_secret_objects(
    config: &ever_one_secrets_api::config::ConfigResolver,
    workload: &Workload,
    subject: &Subject,
    cx: &standard::Context,
) -> Result<Vec<ever_one_k8s_render::objects::Object>, TargetError> {
    let (_, secrets) = standard::operator(workload, cx)
        .map_err(|refused| TargetError::Invalid(refused.join("; ")))?;
    let mut out = Vec::new();
    for secret in secrets {
        let mut body = secret.body;
        let name = body["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        for (key, reference) in &secret.refs {
            let value =
                read_value(config, subject, reference, &format!("Secret/{name}/{key}")).await?;
            body["stringData"][key.as_str()] = Value::String(value);
        }
        out.extend(ever_one_k8s_render::objects::Object::from_body(body));
    }
    Ok(out)
}

/// The env Secrets of `workload` with their values, read just in time through `config`
/// (decision 14). A value that cannot be read fails the apply, retried with the same key.
async fn env_secret_objects(
    config: &ever_one_secrets_api::config::ConfigResolver,
    workload: &Workload,
    subject: &Subject,
    cx: &standard::Context,
) -> Result<Vec<ever_one_k8s_render::objects::Object>, TargetError> {
    let secrets = standard::env_secrets(workload, cx)
        .map_err(|refused| TargetError::Invalid(refused.join("; ")))?;
    let mut out = Vec::new();
    for secret in &secrets {
        let mut values = BTreeMap::new();
        for (var, reference) in &secret.refs {
            // Read before anything is written: a reference that does not resolve fails the apply
            // by its name, with nothing of the release half applied. A value never appears in an
            // error, only the reference.
            let value = config
                .materialize(subject.workspace, &reference.pinned)
                .await
                .map_err(|e| {
                    let at = format!(
                        "processes/{}/env/{var} (`{}`)",
                        secret.process, reference.name
                    );
                    match e {
                        ever_one_core::OneError::NotConfigured(_)
                        | ever_one_core::OneError::NotFound(_)
                        | ever_one_core::OneError::Forbidden(_)
                        | ever_one_core::OneError::Invalid(_) => {
                            TargetError::Invalid(format!("{at}: the secret value does not resolve"))
                        }
                        _ => TargetError::Transient(format!(
                            "{at}: the secret value could not be read now"
                        )),
                    }
                })?;
            values.insert(var.clone(), value.expose().to_owned());
        }
        let body = standard::env_secret_object(cx, secret, &values);
        out.extend(ever_one_k8s_render::objects::Object::from_body(body));
    }
    Ok(out)
}

// ── the drift checkup ────────────────────────────────────────────────────────────────────────

/// The annotation (on an object or on its namespace) that stops the checkup from re-applying
/// it (decision 23): a person is changing it by hand.
pub const PAUSED: &str = "one.ever.co/paused";

/// What one checkup of a cluster found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drift {
    /// Per resource, the objects another manager had changed (or removed) and that were
    /// applied again: `kind/name`.
    pub restored: Vec<(Subject, Vec<String>)>,
    /// Objects left as they are because they or their namespace carry `one.ever.co/paused`.
    pub paused: Vec<String>,
    /// Resources looked at.
    pub resources: usize,
}

fn is_paused(object: &Value) -> bool {
    object["metadata"]["annotations"][PAUSED] == "true"
        || object["metadata"]["labels"][PAUSED] == "true"
}

/// The namespaces a checkup looks through: the prepared ones, else every namespace Ever One
/// manages there (with its object, for the paused annotation).
async fn checkup_namespaces(connected: &Connected) -> Result<Vec<(String, Value)>, TargetError> {
    if !connected.settings.precreated.is_empty() {
        let mut out = Vec::new();
        for ns in &connected.settings.precreated {
            let found = kube(
                connected
                    .client
                    .get(&format!("/api/v1/namespaces/{ns}"))
                    .await,
            )?;
            out.push((ns.clone(), found.unwrap_or(Value::Null)));
        }
        return Ok(out);
    }
    let listed = kube(
        connected
            .client
            .list(
                "/api/v1/namespaces",
                &format!(
                    "labelSelector={}",
                    encode_query(&format!("{}=true", label::MANAGED))
                ),
                1000,
            )
            .await,
    )?;
    Ok(listed
        .items
        .into_iter()
        .filter_map(|ns| {
            let name = ns["metadata"]["name"].as_str()?.to_owned();
            Some((name, ns))
        })
        .collect())
}

/// The resources whose journal in `ns` holds a workload: `(subject, workload)`.
async fn journals_in(client: &Client, ns: &str) -> Result<Vec<(Subject, Workload)>, TargetError> {
    let listed = kube(
        client
            .list(
                &format!("/api/v1/namespaces/{ns}/configmaps"),
                &format!("labelSelector={}", encode_query(JOURNAL_LABEL)),
                1000,
            )
            .await,
    )?;
    Ok(listed
        .items
        .iter()
        .filter_map(|cm| {
            let subject = serde_json::from_str(cm["data"]["subject"].as_str()?).ok()?;
            let workload = serde_json::from_str(cm["data"]["workload"].as_str()?).ok()?;
            Some((subject, workload))
        })
        .collect())
}

/// The first field of `desired` that `live` does not hold with the same value, as a path
/// (`spec.replicas`, `spec.template.spec.containers[0].env`); `None` when every field holds. What
/// the API server adds (defaults, status, bookkeeping) does not count, and neither does an empty
/// field it does not store; lists must match element by element.
fn drifted(live: &Value, desired: &Value) -> Option<String> {
    fn empty(v: &Value) -> bool {
        match v {
            Value::Null => true,
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        }
    }
    match (live, desired) {
        (Value::Object(l), Value::Object(d)) => d
            .iter()
            .find_map(|(k, v)| match l.get(k) {
                None if empty(v) => None,
                None => Some(k.clone()),
                Some(lv) => drifted(lv, v).map(|rest| {
                    if rest.starts_with('[') {
                        format!("{k}{rest}")
                    } else {
                        format!("{k}.{rest}")
                    }
                }),
            })
            .map(|p| p.trim_end_matches('.').to_owned()),
        (Value::Array(l), Value::Array(d)) if l.len() == d.len() => l
            .iter()
            .zip(d)
            .enumerate()
            .find_map(|(i, (a, b))| drifted(a, b).map(|rest| format!("[{i}].{rest}")))
            .map(|p| p.trim_end_matches('.').to_owned()),
        (l, d) if l == d => None,
        _ => Some(String::new()),
    }
}

/// Applies again each of `objects` that no longer holds what Ever One wrote; answers `kind/name`
/// of each one repaired, and of each paused one. A missing object is left to the next apply (a
/// destroy may be under way).
async fn restore(
    place: &Place,
    objects: &ObjectSet,
) -> Result<(Vec<String>, Vec<String>), TargetError> {
    let mut restored = Vec::new();
    let mut paused = Vec::new();
    for object in objects.objects() {
        let path = object.path();
        let what = format!("{}/{}", object.info.kind, object.name);
        let Some(live) = kube(place.client.get(&path).await)? else {
            continue;
        };
        if is_paused(&live) {
            paused.push(what);
        } else if let Some(field) = drifted(&live, &object.body) {
            kube(place.client.apply(&path, &object.body).await)?;
            restored.push(format!("{what} ({field})"));
        }
    }
    Ok((restored, paused))
}

impl KubernetesTarget {
    /// One drift checkup of `target`'s cluster (decision 23): every resource whose journal holds
    /// a workload is rendered again and its objects applied again, so a field another manager
    /// changed returns to what Ever One wrote. Fields Ever One does not write (an autoscaler's
    /// `replicas`) are never touched. Nothing is pruned here: removing objects is an apply's.
    ///
    /// # Errors
    /// The cluster could not be reached or refused a read or a write.
    pub async fn checkup(&self, target: &TargetRow) -> Result<Drift, TargetError> {
        let connected = self.connector.connect(target).await?;
        let mut drift = Drift::default();
        for (ns, namespace) in checkup_namespaces(&connected).await? {
            let journals = journals_in(&connected.client, &ns).await?;
            if is_paused(&namespace) {
                drift.paused.extend(
                    journals
                        .iter()
                        .map(|(s, _)| format!("Namespace/{ns} ({})", s.resource)),
                );
                continue;
            }
            for (subject, workload) in journals {
                drift.resources += 1;
                let place = self.place(target, &subject).await?;
                // The workload was applied here; a render it now refuses (the cluster's settings
                // changed) is left to the next apply.
                let Ok(objects) = render(&workload, &place.cx) else {
                    continue;
                };
                let (restored, paused) = restore(&place, &objects).await?;
                drift.paused.extend(paused);
                if !restored.is_empty() {
                    drift.restored.push((subject, restored));
                }
            }
        }
        Ok(drift)
    }
}

// ── the orphan report ────────────────────────────────────────────────────────────────────────

/// An object labelled as a resource's that no inventory of that resource holds: someone made or
/// labelled it by hand, or an apply of an older build left it. Reported, never deleted
/// (decision 23).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct Orphan {
    /// The namespace.
    pub namespace: String,
    /// `apps/v1`, …
    pub api_version: String,
    /// `Deployment`, …
    pub kind: String,
    /// The object's name.
    pub name: String,
    /// The resource its label names.
    pub resource: String,
}

/// The inventories in `ns`, by the resource's label value; `None` for a resource with a journal
/// written before inventories (its objects cannot be told apart and are not reported).
async fn inventories_in(
    client: &Client,
    ns: &str,
) -> Result<BTreeMap<String, Option<BTreeSet<Entry>>>, TargetError> {
    let listed = kube(
        client
            .list(
                &format!("/api/v1/namespaces/{ns}/configmaps"),
                &format!("labelSelector={}", encode_query(JOURNAL_LABEL)),
                1000,
            )
            .await,
    )?;
    let mut out: BTreeMap<String, Option<BTreeSet<Entry>>> = BTreeMap::new();
    for journal in &listed.items {
        let Some(resource) = journal["metadata"]["labels"][JOURNAL_LABEL].as_str() else {
            continue;
        };
        let inventory = journal["data"]["inventory"].as_str().map(parse_inventory);
        // A resource with a per-ref instance has a journal each: the union of their inventories.
        let slot = out
            .entry(resource.to_owned())
            .or_insert_with(|| Some(BTreeSet::new()));
        match (slot.as_mut(), inventory) {
            (Some(all), Some(more)) => all.extend(more),
            _ => *slot = None,
        }
    }
    Ok(out)
}

impl KubernetesTarget {
    /// What `workload` becomes on `target` for `subject` (spec 028 §5, the render preview): the
    /// namespace and the resource's objects, rendered with the cluster's settings exactly as an
    /// apply renders them. Nothing is written to the cluster.
    ///
    /// # Errors
    /// The cluster is no active attached cluster; the render refuses part of the workload, by
    /// name.
    pub async fn preview(
        &self,
        target: &TargetRow,
        subject: &Subject,
        workload: &Workload,
    ) -> Result<(String, ObjectSet), TargetError> {
        let place = self.place(target, subject).await?;
        let objects = render(workload, &place.cx)?;
        Ok((place.cx.namespace, objects))
    }
}

impl KubernetesTarget {
    /// The resources Ever One runs on `target`'s cluster: every journal that holds a workload.
    ///
    /// # Errors
    /// The cluster could not be reached or refused a read.
    pub async fn placed(&self, target: &TargetRow) -> Result<Vec<Subject>, TargetError> {
        let connected = self.connector.connect(target).await?;
        let mut out = Vec::new();
        for (ns, _) in checkup_namespaces(&connected).await? {
            out.extend(
                journals_in(&connected.client, &ns)
                    .await?
                    .into_iter()
                    .map(|(subject, _)| subject),
            );
        }
        Ok(out)
    }
}

impl KubernetesTarget {
    /// The orphans on `target`'s cluster: objects of the kinds a resource is made of, labelled
    /// as a resource's, that no inventory of that resource holds (including every labelled object
    /// of a resource with no journal at all). Nothing is deleted.
    ///
    /// # Errors
    /// The cluster could not be reached or refused a read.
    pub async fn orphans(&self, target: &TargetRow) -> Result<Vec<Orphan>, TargetError> {
        let connected = self.connector.connect(target).await?;
        let mut orphans = Vec::new();
        for (ns, _) in checkup_namespaces(&connected).await? {
            let inventories = inventories_in(&connected.client, &ns).await?;
            for (api, kind) in RESOURCE_KINDS {
                let Some(info) = KINDS
                    .iter()
                    .find(|k| k.api_version == *api && k.kind == *kind)
                else {
                    continue;
                };
                let listed = kube(
                    connected
                        .client
                        .list(
                            &collection_path(info, Some(&ns)),
                            &format!("labelSelector={}", encode_query(label::RESOURCE)),
                            1000,
                        )
                        .await,
                )?;
                for item in &listed.items {
                    let (Some(name), Some(resource)) = (
                        item["metadata"]["name"].as_str(),
                        item["metadata"]["labels"][label::RESOURCE].as_str(),
                    ) else {
                        continue;
                    };
                    let entry = Entry {
                        api_version: (*api).to_owned(),
                        kind: (*kind).to_owned(),
                        name: name.to_owned(),
                    };
                    let held = match inventories.get(resource) {
                        None => false,
                        Some(None) => true,
                        Some(Some(inventory)) => inventory.contains(&entry),
                    };
                    if !held {
                        orphans.push(Orphan {
                            namespace: ns.clone(),
                            api_version: entry.api_version,
                            kind: entry.kind,
                            name: entry.name,
                            resource: resource.to_owned(),
                        });
                    }
                }
            }
        }
        orphans.sort();
        Ok(orphans)
    }
}

// ── observe ──────────────────────────────────────────────────────────────────────────────────

fn annotation_of(object: &Value, key: &str) -> Option<String> {
    object["metadata"]["annotations"][key]
        .as_str()
        .map(str::to_owned)
}

fn template_annotation(object: &Value, key: &str) -> Option<String> {
    object["spec"]["template"]["metadata"]["annotations"][key]
        .as_str()
        .map(str::to_owned)
}

fn count(value: &Value) -> u32 {
    value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0)
}

/// What the pods of one definition say.
#[derive(Default)]
struct PodsOf {
    ready: u32,
    restarts: u32,
    last_exit: Option<ExitInfo>,
    crash_loop: bool,
    running_not_ready: bool,
    image_pull: Option<String>,
}

fn pods_of(pods: &[&Value]) -> PodsOf {
    let mut out = PodsOf::default();
    for pod in pods {
        let statuses = pod["status"]["containerStatuses"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let ready = !statuses.is_empty() && statuses.iter().all(|s| s["ready"] == true);
        if ready && pod["metadata"]["deletionTimestamp"].is_null() {
            out.ready += 1;
        }
        for s in &statuses {
            out.restarts += count(&s["restartCount"]);
            let waiting = s["state"]["waiting"]["reason"].as_str().unwrap_or_default();
            if waiting == "CrashLoopBackOff" {
                out.crash_loop = true;
            }
            if matches!(
                waiting,
                "ImagePullBackOff" | "ErrImagePull" | "InvalidImageName"
            ) {
                out.image_pull = Some(
                    s["state"]["waiting"]["message"]
                        .as_str()
                        .unwrap_or(waiting)
                        .to_owned(),
                );
            }
            let ended = if s["lastState"]["terminated"].is_object() {
                &s["lastState"]["terminated"]
            } else {
                &s["state"]["terminated"]
            };
            if let Some(code) = ended["exitCode"]
                .as_i64()
                .and_then(|c| i32::try_from(c).ok())
            {
                out.last_exit = Some(ExitInfo {
                    code,
                    reason: ended["reason"].as_str().map(str::to_lowercase),
                });
                if code != 0 && count(&s["restartCount"]) > 0 {
                    out.crash_loop = true;
                }
            }
            if s["state"]["running"].is_object() && s["ready"] != true {
                out.running_not_ready = true;
            }
        }
    }
    out
}

fn observe_process(
    deployment: &Value,
    sets: &[&Value],
    pods: &[&Value],
) -> Option<ProcessObserved> {
    let name = deployment["metadata"]["labels"][label::PROCESS]
        .as_str()?
        .to_owned();
    let template = annotation_of(deployment, annotation::TEMPLATE_HASH);
    // What the cluster runs now (an autoscaler moves it) and what the workload asked for.
    let live = count(&deployment["spec"]["replicas"]);
    let desired = annotation_of(deployment, annotation::REPLICAS)
        .and_then(|r| r.parse().ok())
        .unwrap_or(live);
    // The Deployment's current `ReplicaSet` has its revision; the template's hash is the
    // fallback for a set the controller has not annotated yet.
    let revision = annotation_of(deployment, "deployment.kubernetes.io/revision");
    let is_new = |set: &Value| match (
        &revision,
        annotation_of(set, "deployment.kubernetes.io/revision"),
    ) {
        (Some(want), Some(have)) => *want == have,
        _ => template_annotation(set, annotation::TEMPLATE_HASH) == template,
    };
    let new_set = sets.iter().find(|s| is_new(s));
    let old: Vec<&&Value> = sets
        .iter()
        .filter(|s| !is_new(s) && count(&s["status"]["replicas"]) > 0)
        .collect();
    let new_pods: Vec<&Value> = pods
        .iter()
        .copied()
        .filter(|p| {
            p["metadata"]["annotations"][annotation::TEMPLATE_HASH].as_str() == template.as_deref()
        })
        .collect();
    let facts = pods_of(&new_pods);
    let ready = new_set.map_or(0, |s| count(&s["status"]["readyReplicas"]));
    let previous = old
        .iter()
        .max_by_key(|s| count(&s["status"]["readyReplicas"]))
        .map(|s| PreviousDefinition {
            spec_hash: annotation_of(s, annotation::SPEC_HASH),
            image_digest: template_annotation(s, annotation::IMAGE_DIGEST),
            ready_replicas: count(&s["status"]["readyReplicas"]),
        });
    let generation_seen = deployment["status"]["observedGeneration"].as_i64()
        >= deployment["metadata"]["generation"].as_i64();
    // Right after a scale-down the set still counts the pods it is about to remove: the process
    // has settled only once its set has seen its own spec and holds exactly the count asked for.
    let set_settled = new_set.map_or(live == 0, |s| {
        s["status"]["observedGeneration"].as_i64() >= s["metadata"]["generation"].as_i64()
            && count(&s["status"]["replicas"]) == live
    });
    let state = if facts.crash_loop || facts.image_pull.is_some() {
        ProcessState::Degraded
    } else if previous.is_none() && generation_seen && set_settled && ready >= live {
        ProcessState::Running
    } else if facts.running_not_ready {
        ProcessState::NotReady
    } else {
        ProcessState::Starting
    };
    let mut conditions = vec![Condition {
        kind: "ready".into(),
        status: state == ProcessState::Running,
        reason: None,
        message: None,
    }];
    if let Some(message) = facts.image_pull {
        conditions.push(Condition {
            kind: "image-pulled".into(),
            status: false,
            reason: Some("image-pull".into()),
            message: Some(message),
        });
    }
    if facts.crash_loop {
        conditions.push(Condition {
            kind: "crash-loop".into(),
            status: true,
            reason: None,
            message: None,
        });
    }
    Some(ProcessObserved {
        name,
        spec_hash: annotation_of(deployment, annotation::SPEC_HASH),
        template_hash: template,
        desired_replicas: desired,
        ready_replicas: ready,
        previous,
        image_digest: annotation_of(deployment, annotation::IMAGE_DIGEST),
        restarts: facts.restarts,
        last_exit: facts.last_exit,
        state,
        conditions,
    })
}

/// What an operator runs for `applied` (spec 035 / H14 decision 11): each process of the applied
/// workload with its definition, ready when the operator's `Cluster` reports every instance
/// ready, and the applied volumes (the operator holds their claims). Nothing when the `Cluster`
/// is gone.
async fn observe_operator(
    place: &Place,
    subject: &Subject,
    applied: &Workload,
) -> Result<Observed, TargetError> {
    let Some(cluster) = applied
        .cluster_objects
        .iter()
        .find(|o| o["kind"] == "Cluster")
    else {
        return Ok(Observed::absent(subject.clone()));
    };
    let name = cluster["metadata"]["name"].as_str().unwrap_or_default();
    let Some(info) = kind_info(
        cluster["apiVersion"].as_str().unwrap_or_default(),
        "Cluster",
    ) else {
        return Ok(Observed::absent(subject.clone()));
    };
    let path = format!(
        "{}/{name}",
        collection_path(info, Some(&place.cx.namespace))
    );
    let Some(found) = kube(place.client.get(&path).await)? else {
        return Ok(Observed::absent(subject.clone()));
    };
    let wanted = found["spec"]["instances"].as_u64().unwrap_or(1);
    let ready = found["status"]["readyInstances"].as_u64().unwrap_or(0);
    let healthy = wanted > 0 && ready >= wanted;
    let phase = found["status"]["phase"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let hashes = applied.process_hashes();
    let processes = applied
        .processes
        .iter()
        .map(|p| ProcessObserved {
            name: p.name.clone(),
            spec_hash: hashes.get(&p.name).cloned(),
            template_hash: Some(ever_one_deploy_api::workload_target::template_hash(p)),
            desired_replicas: p.replicas,
            ready_replicas: if healthy { p.replicas } else { 0 },
            previous: None,
            image_digest: Some(p.image.digest.clone()),
            restarts: 0,
            last_exit: None,
            state: if healthy {
                ProcessState::Running
            } else {
                ProcessState::Starting
            },
            conditions: vec![Condition {
                kind: "ready".into(),
                status: healthy,
                reason: None,
                // The operator's own words for where the database is.
                message: (!phase.is_empty()).then(|| phase.clone()),
            }],
        })
        .collect();
    let volumes = applied
        .volumes
        .iter()
        .map(|v| PartObserved {
            name: v.name.clone(),
            // As the contract hashes a part: its canonical JSON.
            hash: Some(ever_one_deploy_api::workload::sha256(
                &ever_one_deploy_api::workload::canonical_json(
                    &serde_json::to_value(v).unwrap_or(Value::Null),
                ),
            )),
        })
        .collect();
    Ok(Observed {
        subject: subject.clone(),
        processes,
        routes: Vec::new(),
        volumes,
    })
}

async fn list(place: &Place, path: &str) -> Result<Vec<Value>, TargetError> {
    Ok(kube(
        place
            .client
            .list(
                path,
                &format!("labelSelector={}", place.cx.selector_query()),
                2000,
            )
            .await,
    )?
    .items)
}

async fn observe_place(place: &Place, subject: &Subject) -> Result<Observed, TargetError> {
    // Spec 035 / H14 decision 11: a workload an operator runs is observed through its operator.
    let applied: Option<Workload> = read_journal(place)
        .await?
        .workload
        .as_deref()
        .and_then(|w| serde_json::from_str(w).ok());
    if let Some(applied) = applied.filter(|w| !w.cluster_objects.is_empty()) {
        return observe_operator(place, subject, &applied).await;
    }
    let ns = &place.cx.namespace;
    let deployments = list(place, &format!("/apis/apps/v1/namespaces/{ns}/deployments")).await?;
    if deployments.is_empty() {
        return Ok(Observed::absent(subject.clone()));
    }
    let sets = list(place, &format!("/apis/apps/v1/namespaces/{ns}/replicasets")).await?;
    let pods = list(place, &format!("/api/v1/namespaces/{ns}/pods")).await?;
    let mut processes = Vec::new();
    for d in &deployments {
        let Some(process) = d["metadata"]["labels"][label::PROCESS].as_str() else {
            continue;
        };
        let of = |o: &&Value| o["metadata"]["labels"][label::PROCESS].as_str() == Some(process);
        let sets: Vec<&Value> = sets.iter().filter(of).collect();
        let pods: Vec<&Value> = pods.iter().filter(of).collect();
        if let Some(observed) = observe_process(d, &sets, &pods) {
            processes.push(observed);
        }
    }
    processes.sort_by(|a, b| a.name.cmp(&b.name));
    let mut routes = Vec::new();
    for path in [
        format!("/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses"),
        format!("/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/httproutes"),
    ] {
        for item in list(place, &path).await? {
            if let Some(name) = item["metadata"]["labels"][label::ROUTE].as_str() {
                routes.push(PartObserved {
                    name: name.to_owned(),
                    hash: annotation_of(&item, annotation::PART_HASH),
                });
            }
        }
    }
    routes.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Observed {
        subject: subject.clone(),
        processes,
        routes,
        volumes: Vec::new(),
    })
}

// ── logs and metrics ─────────────────────────────────────────────────────────────────────────

fn time_ms(stamp: &str) -> i64 {
    time::OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339)
        .map_or(0, |t| {
            i64::try_from(t.unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
        })
}

/// CPU in thousandths of a core from a metrics quantity (`123456789n`, `12u`, `5m`, `1`).
fn usage_millis(quantity: &str) -> f64 {
    let parse = |n: &str, scale: f64| n.parse::<f64>().map_or(0.0, |v| v * scale);
    if let Some(n) = quantity.strip_suffix('n') {
        parse(n, 1e-6)
    } else if let Some(n) = quantity.strip_suffix('u') {
        parse(n, 1e-3)
    } else if let Some(n) = quantity.strip_suffix('m') {
        parse(n, 1.0)
    } else {
        parse(quantity, 1000.0)
    }
}

/// Memory in bytes from a metrics quantity (`12345Ki`, `12Mi`, plain bytes).
fn usage_bytes(quantity: &str) -> f64 {
    for (suffix, scale) in [
        ("Ki", 1024.0),
        ("Mi", 1_048_576.0),
        ("Gi", 1_073_741_824.0),
        ("k", 1000.0),
        ("M", 1e6),
        ("G", 1e9),
    ] {
        if let Some(n) = quantity.strip_suffix(suffix) {
            return n.parse::<f64>().map_or(0.0, |v| v * scale);
        }
    }
    quantity.parse().unwrap_or(0.0)
}

/// Carries one exec session: the caller's input to the command, the command's output back,
/// in order, until the command ends or the caller goes away.
async fn bridge(mut stream: ExecStream, mut peer: ExecPeer) {
    let mut input_open = true;
    loop {
        tokio::select! {
            input = peer.input.recv(), if input_open => {
                let sent = match input {
                    Some(ExecInput::Stdin(bytes)) => stream.stdin(&bytes).await,
                    Some(ExecInput::Resize { cols, rows }) => stream.resize(cols, rows).await,
                    Some(ExecInput::Close) | None => {
                        input_open = false;
                        stream.close_stdin().await
                    }
                };
                if sent.is_err() {
                    break;
                }
            }
            frame = stream.next() => {
                let Some(frame) = frame else { break };
                let (output, last) = match frame {
                    StreamFrame::Stdout(bytes) => (ExecOutput::Stdout(bytes), false),
                    StreamFrame::Stderr(bytes) => (ExecOutput::Stderr(bytes), false),
                    StreamFrame::Exit(code) => (ExecOutput::Exit(code), true),
                };
                if peer.output.send(output).await.is_err() || last {
                    break;
                }
            }
        }
    }
}

#[async_trait]
impl WorkloadTarget for KubernetesTarget {
    fn kind(&self) -> TargetKind {
        TargetKind::Kubernetes
    }

    /// What discovery found (the stored document), plus the verbs this adapter serves: logs
    /// and exec always, metrics where the cluster serves the metrics API (reported as
    /// `autoscaling`).
    fn capabilities(&self, target: &TargetRow) -> Capabilities {
        let mut caps = target.capabilities.clone();
        caps.logs = true;
        caps.metrics = caps.autoscaling;
        caps.exec = true;
        caps.jobs = false;
        caps
    }

    /// The namespace an apply uses (spec 035 / H14), from the cluster's stored settings:
    /// known while the cluster is still being attached, and none for a target without one.
    async fn service_namespace(
        &self,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Option<String>, TargetError> {
        let Some(precreated) = self.connector.prepared(target).await? else {
            return Ok(None);
        };
        let settings = ClusterSettings {
            precreated,
            ..ClusterSettings::default()
        };
        namespace_for(&settings, subject).map(|(namespace, _)| Some(namespace))
    }

    async fn plan(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError> {
        // The refusals depend on the cluster (its route API): render once, writing nothing.
        let place = self.place(target, &observed.subject).await?;
        let rendered = render(desired, &place.cx)?;
        // A team's quota that cannot hold an operator's database refuses it now.
        quota_room(&place, &rendered).await?;
        let mut plan = Plan::diff(desired, observed);
        warn_stop_first(desired, &mut plan);
        Ok(plan)
    }

    async fn apply(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        plan: &Plan,
        key: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        let place = self.place(target, &plan.subject).await?;
        let rendered = render(&plan.desired, &place.cx)?;
        // Decision 14: the processes' secret values, read just in time, in Secrets applied
        // before what reads them (the object set orders them first). An operator's workload
        // (spec 035 / H14) fills its own Secrets the same way.
        let mut secrets = if plan.desired.cluster_objects.is_empty() {
            env_secret_objects(&self.config, &plan.desired, &plan.subject, &place.cx).await?
        } else {
            operator_secret_objects(&self.config, &plan.desired, &plan.subject, &place.cx).await?
        };
        // Spec 035 / H14: an operator's instances get a policy of their own, which needs the
        // API server's address (read now, as the namespace's objects are about to be written).
        if let Some(profile) = standard::operator_profile(&plan.desired) {
            let api = api_server_addresses(&place).await?;
            let policy = ever_one_k8s_render::policy::operator_policy(
                &names::child_name(&place.cx.resource_name(), "operator"),
                &place.cx.namespace,
                &place.cx.selector(),
                profile.namespace,
                profile.instance_port,
                &api,
            );
            secrets.extend(ever_one_k8s_render::objects::Object::from_body(policy));
        }
        let objects = ObjectSet::new(
            rendered
                .objects()
                .iter()
                .cloned()
                .chain(secrets.iter().cloned())
                .collect(),
        );
        ensure_namespace(&place).await?;
        ensure_issuer(&place, &objects).await?;
        ensure_quota(&place, Some(&objects)).await?;
        let mut journal = read_journal(&place).await?;
        if journal.keys.iter().any(|k| k == key.as_str()) {
            return Ok(Applied {
                changed: Vec::new(),
                replayed: true,
            });
        }
        let mut keep: BTreeSet<Entry> = objects.objects().iter().map(Entry::of).collect();
        // The env Secrets of the last applies stay for a rollback (decision 14).
        journal
            .env_secrets
            .push(secrets.iter().map(|s| Entry::of(s).name).collect());
        let excess = journal
            .env_secrets
            .len()
            .saturating_sub(ENV_SECRET_RELEASES);
        journal.env_secrets.drain(..excess);
        keep.extend(journal.env_secrets.iter().flatten().map(|name| Entry {
            api_version: "v1".to_owned(),
            kind: "Secret".to_owned(),
            name: name.clone(),
        }));
        let before = journal.inventory.take();
        // The inventory first holds what is there and what is about to be: an apply cut short
        // leaves nothing the next one cannot find.
        if let Some(before) = &before {
            journal.inventory = Some(before.union(&keep).cloned().collect());
            write_journal(&place, &plan.subject, journal.clone(), None).await?;
        }
        for object in objects.objects() {
            kube(place.client.apply(&object.path(), &object.body).await)?;
        }
        prune(&place, &keep, before.as_ref()).await?;
        journal.workload = Some(plan.desired.canonical_json());
        journal.inventory = Some(keep);
        write_journal(&place, &plan.subject, journal, Some(&key)).await?;
        Ok(Applied {
            changed: plan
                .lines()
                .filter(|c| c.action != PlanAction::Noop)
                .map(|c| c.name.clone())
                .collect(),
            replayed: false,
        })
    }

    async fn observe(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        let place = self.place(target, subject).await?;
        observe_place(&place, subject).await
    }

    async fn logs(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: LogQuery,
    ) -> Result<LogStream, TargetError> {
        let place = self.place(target, subject).await?;
        let ns = &place.cx.namespace;
        let mut pods = list(&place, &format!("/api/v1/namespaces/{ns}/pods")).await?;
        pods.retain(|p| {
            query
                .process
                .as_deref()
                .is_none_or(|want| p["metadata"]["labels"][label::PROCESS].as_str() == Some(want))
        });
        pods.sort_by(|a, b| {
            let key = |p: &Value| {
                (
                    p["metadata"]["labels"][label::PROCESS]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    p["metadata"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            };
            key(a).cmp(&key(b))
        });
        let mut lines = Vec::new();
        let mut replicas: BTreeMap<String, u32> = BTreeMap::new();
        for pod in &pods {
            let name = pod["metadata"]["name"].as_str().unwrap_or_default();
            let process = pod["metadata"]["labels"][label::PROCESS]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let replica = {
                let next = replicas.entry(process.clone()).or_insert(0);
                let r = *next;
                *next += 1;
                r
            };
            if query.replica.is_some_and(|want| want != replica) {
                continue;
            }
            let container = pod["spec"]["containers"][0]["name"]
                .as_str()
                .unwrap_or_default();
            let path = format!(
                "/api/v1/namespaces/{ns}/pods/{name}/log?container={container}&timestamps=true&limitBytes={LOG_BYTES}"
            );
            let answer = kube(
                place
                    .client
                    .call(reqwest::Method::GET, &path, ever_one_k8s_apply::Body::None)
                    .await,
            )?;
            if !answer.status.is_success() {
                continue;
            }
            let uid = pod["metadata"]["uid"].as_str().unwrap_or(name);
            for (i, line) in answer.text().lines().enumerate() {
                let (stamp, message) = line.split_once(' ').unwrap_or(("", line));
                lines.push(LogLine {
                    cursor: format!("{}:{i:08}", uid.chars().take(13).collect::<String>()),
                    process: process.clone(),
                    replica,
                    output: LogOutput::Stdout,
                    time_unix_ms: time_ms(stamp),
                    message: message.to_owned(),
                });
            }
        }
        if let Some(after) = &query.after {
            match lines.iter().position(|l| &l.cursor == after) {
                Some(at) => {
                    lines.drain(..=at);
                }
                None => lines.clear(),
            }
        } else if let Some(tail) = query.tail {
            let keep = usize::try_from(tail).unwrap_or(usize::MAX);
            let start = lines.len().saturating_sub(keep);
            lines.drain(..start);
        }
        lines.truncate(usize::try_from(query.effective_limit()).unwrap_or(usize::MAX));
        Ok(LogStream::from_lines(lines))
    }

    async fn exec(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        request: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        if request.mode != ExecMode::Exec || request.rendezvous.is_some() {
            return Err(TargetError::unsupported(
                "attach, debug, forward and console rendezvous (spec H18)",
            ));
        }
        if request.command.is_empty() {
            return Err(TargetError::Invalid("exec needs a command".into()));
        }
        let place = self.place(target, subject).await?;
        let ns = &place.cx.namespace;
        let mut pods: Vec<Value> = list(&place, &format!("/api/v1/namespaces/{ns}/pods"))
            .await?
            .into_iter()
            .filter(|p| {
                p["metadata"]["labels"][label::PROCESS].as_str() == Some(request.process.as_str())
                    && p["status"]["phase"] == "Running"
                    && p["metadata"]["deletionTimestamp"].is_null()
            })
            .collect();
        pods.sort_by(|a, b| {
            a["metadata"]["name"]
                .as_str()
                .cmp(&b["metadata"]["name"].as_str())
        });
        let index = request
            .replica
            .map_or(0, |r| usize::try_from(r).unwrap_or(usize::MAX));
        let pod = pods.get(index).ok_or_else(|| {
            TargetError::Invalid(format!("process `{}` does not run here", request.process))
        })?;
        let name = pod["metadata"]["name"].as_str().unwrap_or_default();
        let container = pod["spec"]["containers"][0]["name"]
            .as_str()
            .unwrap_or_default();
        let mut query = format!(
            "container={}&stdin=true&stdout=true&stderr={}&tty={}",
            encode_query(container),
            !request.tty,
            request.tty
        );
        for arg in &request.command {
            query.push_str("&command=");
            query.push_str(&encode_query(arg));
        }
        let mut stream = kube(
            place
                .client
                .exec(&format!("/api/v1/namespaces/{ns}/pods/{name}/exec?{query}"))
                .await,
        )?;
        if let Some((cols, rows)) = request.size {
            kube(stream.resize(cols, rows).await)?;
        }
        let (session, peer) = ExecSession::pair();
        // A live session, not a durable operation: it ends with the command or the caller.
        tokio::spawn(bridge(stream, peer));
        Ok(session)
    }

    async fn metrics(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: MetricsQuery,
    ) -> Result<MetricSeries, TargetError> {
        if !self.capabilities(target).metrics {
            return Err(TargetError::unsupported("metrics"));
        }
        let place = self.place(target, subject).await?;
        let ns = &place.cx.namespace;
        let items = list(
            &place,
            &format!("/apis/metrics.k8s.io/v1beta1/namespaces/{ns}/pods"),
        )
        .await?;
        let mut cpu: BTreeMap<String, (i64, f64)> = BTreeMap::new();
        let mut memory: BTreeMap<String, (i64, f64)> = BTreeMap::new();
        for item in &items {
            let Some(process) = item["metadata"]["labels"][label::PROCESS].as_str() else {
                continue;
            };
            if query.process.as_deref().is_some_and(|want| want != process) {
                continue;
            }
            let at = time_ms(item["timestamp"].as_str().unwrap_or_default()) / 1000;
            for c in item["containers"].as_array().into_iter().flatten() {
                let c_cpu = usage_millis(c["usage"]["cpu"].as_str().unwrap_or("0"));
                let c_mem = usage_bytes(c["usage"]["memory"].as_str().unwrap_or("0"));
                let e = cpu.entry(process.to_owned()).or_insert((at, 0.0));
                e.1 += c_cpu;
                let e = memory.entry(process.to_owned()).or_insert((at, 0.0));
                e.1 += c_mem;
            }
        }
        let wanted = |name: &str| query.names.is_empty() || query.names.iter().any(|n| n == name);
        let mut series = Vec::new();
        for (name, unit, values) in [
            (conformance::METRIC_CPU, "millicores", &cpu),
            (conformance::METRIC_MEMORY, "bytes", &memory),
        ] {
            if !wanted(name) {
                continue;
            }
            for (process, (at, value)) in values {
                series.push(Series {
                    name: name.to_owned(),
                    process: process.clone(),
                    replica: None,
                    unit: unit.to_owned(),
                    points: vec![MetricPoint {
                        at_unix: *at,
                        value: *value,
                    }],
                });
            }
        }
        Ok(MetricSeries { series })
    }

    /// Spec H21 through the cluster's API server: the process's `Service` port, proxied
    /// (`…/services/<name>:<port>/proxy<path>`, the `services/proxy` grant of the RBAC table).
    /// Never a route: the call reaches the process at its own address. A process that does not
    /// run here, or a port no other process may call (`expose: none` has no `Service` port), is
    /// refused by name; a process without a ready replica answers the API server's 503.
    async fn http_call(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        port: &str,
        request: HttpRequest,
    ) -> Result<HttpResponse, TargetError> {
        let place = self.place(target, subject).await?;
        let ns = &place.cx.namespace;
        let service = standard::process_object_name(&place.cx, process);
        let Some(found) = kube(
            place
                .client
                .get(&format!("/api/v1/namespaces/{ns}/services/{service}"))
                .await,
        )?
        else {
            return Err(TargetError::Invalid(format!(
                "`{process}` does not run here"
            )));
        };
        if !found["spec"]["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|p| p["name"] == port)
        {
            return Err(TargetError::Invalid(format!(
                "`{process}` has no port `{port}` that other processes may call"
            )));
        }
        let method = reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|_| {
            TargetError::Invalid(format!("`{}` is not an HTTP method", request.method))
        })?;
        let path = if request.path.starts_with('/') {
            request.path.clone()
        } else {
            format!("/{}", request.path)
        };
        let answer = place
            .client
            .proxy(
                method,
                &format!("/api/v1/namespaces/{ns}/services/{service}:{port}/proxy{path}"),
                &request.headers,
                request.body,
                HTTP_CALL_BYTES,
            )
            .await
            .map_err(|e| match e {
                KubeError::Invalid(why) => TargetError::Invalid(why),
                other => target_error(&other),
            })?;
        Ok(HttpResponse {
            status: answer.status.as_u16(),
            headers: answer.headers,
            body: answer.body,
        })
    }

    async fn destroy(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        let place = self.place(target, subject).await?;
        ensure_namespace(&place).await?;
        let mut journal = read_journal(&place).await?;
        if journal.keys.iter().any(|k| k == key.as_str()) {
            return Ok(());
        }
        prune(&place, &BTreeSet::new(), journal.inventory.as_ref()).await?;
        ensure_quota(&place, None).await?;
        journal.workload = None;
        journal.inventory = Some(BTreeSet::new());
        write_journal(&place, subject, journal, Some(&key)).await
    }

    async fn export(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<ExportArtifacts, TargetError> {
        let place = self.place(target, subject).await?;
        let observed = observe_place(&place, subject).await?;
        let journal = read_journal(&place).await?;
        let workload: Option<Workload> = journal
            .workload
            .as_deref()
            .and_then(|w| serde_json::from_str(w).ok());
        let (false, Some(workload)) = (observed.is_absent(), workload) else {
            return Err(TargetError::Invalid(
                "nothing of this resource runs on the cluster".into(),
            ));
        };
        let objects = render(&workload, &place.cx)?;
        let manifests: Vec<&Value> = objects.objects().iter().map(|o| &o.body).collect();
        Ok(ExportArtifacts {
            artifacts: vec![
                ExportArtifacts::workload_artifact(&workload),
                Artifact {
                    name: "manifests.json".to_owned(),
                    kind: ArtifactKind::Manifest,
                    media_type: "application/json".to_owned(),
                    content: ArtifactContent::Inline(
                        serde_json::to_string_pretty(&manifests).unwrap_or_default(),
                    ),
                },
            ],
        })
    }
}

/// Spec 026 / H05 decision 14 on Kubernetes: a singleton's Deployment recreates (the render), so
/// replacing it stops the running replica before the new one starts. The plan says so before the
/// deploy, as the node target's does; a `GitOps` target's plan says it of what its controller
/// will do.
pub(crate) fn warn_stop_first(desired: &Workload, plan: &mut Plan) {
    for p in desired.processes.iter().filter(|p| p.singleton) {
        if plan
            .process(&p.name)
            .is_some_and(|line| line.action == PlanAction::Replace)
        {
            plan.warnings.push(format!(
                "`{}` is a singleton: its replica stops before the new one starts, so it does not run in between",
                p.name
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::Workload;
    use ever_one_deploy_api::workload_target::{
        Observed, Plan, ProcessObserved, ProcessState, Subject,
    };
    use serde_json::json;

    use super::{Entry, drifted, inventory_lines, is_paused, parse_inventory, warn_stop_first};

    /// Spec 035 / H14: the namespace an apply uses, which a database's host names: one per
    /// project environment (a per-ref instance its own), or the one a person prepared.
    #[test]
    fn the_service_namespace_is_the_one_an_apply_uses() {
        use ever_one_k8s_render::names;
        let subject = Subject::new(ever_one_core::WorkspaceId::new(), "prj_1", "env_1", "res_1");
        let managed = super::ClusterSettings::default();
        assert_eq!(
            super::namespace_for(&managed, &subject).unwrap(),
            (names::namespace_name("prj_1", "env_1", None, None), true)
        );
        let instance = subject.clone().with_instance("pr-42");
        assert_eq!(
            super::namespace_for(&managed, &instance).unwrap().0,
            names::namespace_name("prj_1", "env_1", Some("pr-42"), None)
        );
        let prepared = super::ClusterSettings {
            precreated: vec!["team-a".to_owned()],
            ..super::ClusterSettings::default()
        };
        assert_eq!(
            super::namespace_for(&prepared, &subject).unwrap(),
            ("team-a".to_owned(), false)
        );
        let several = super::ClusterSettings {
            precreated: vec!["team-a".to_owned(), "team-b".to_owned()],
            ..super::ClusterSettings::default()
        };
        assert!(super::namespace_for(&several, &subject).is_err());
    }

    /// A connector to one stand-in API server.
    struct OneServer(String);

    #[async_trait::async_trait]
    impl super::Connector for OneServer {
        async fn connect(
            &self,
            _target: &ever_one_deploy_api::workload_target::TargetRow,
        ) -> Result<super::Connected, ever_one_deploy_api::workload_target::TargetError> {
            Ok(super::Connected {
                client: super::Client::new(reqwest::Client::new(), &self.0, "t"),
                settings: super::ClusterSettings::default(),
            })
        }
    }

    /// Decision 12: the namespace's quota counts every Ever One workload in it, this
    /// resource at the larger of what runs and what is about to (a resource growing or
    /// shrinking is never refused by its own quota), every claim, and a fifth more; with the
    /// quota off for the cluster it is removed; a namespace a person prepared gets none. Control:
    /// after a destroy only the other resource counts.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one scenario: apply, destroy, quota off and a prepared namespace on one stand-in"
    )]
    async fn the_namespace_quota_counts_every_workload_in_it() {
        use axum::http::{Method, StatusCode};
        use ever_one_k8s_apply::testing::FakeApiServer;
        use ever_one_k8s_render::names;

        let subject = Subject::new(ever_one_core::WorkspaceId::new(), "prj_1", "env_1", "res_1");
        let ns = names::namespace_name("prj_1", "env_1", None, None);
        let deployment = |resource: &str, replicas: u64, cpu: &str, memory: &str| {
            json!({ "metadata": { "name": format!("{resource}-web"),
                                  "labels": { names::label::RESOURCE: resource } },
                    "spec": { "replicas": replicas, "template": { "spec": { "containers": [
                        { "resources": { "limits": { "cpu": cpu, "memory": memory } } }] } } } })
        };
        let fake = FakeApiServer::new();
        let listed = json!([
            deployment("res_2", 1, "200m", "128Mi"),
            // This resource as it runs now: bigger than what it is about to become.
            deployment("res_1", 1, "2", "2Gi"),
        ]);
        let ns_for = ns.clone();
        fake.answer_with(move |r| {
            let list = |items: serde_json::Value| {
                Some((StatusCode::OK, json!({ "items": items, "metadata": {} })))
            };
            if r.method != Method::GET {
                return None;
            }
            if r.path == format!("/apis/apps/v1/namespaces/{ns_for}/deployments") {
                assert!(
                    r.query.as_deref().is_some_and(|q| q.contains("managed-by")),
                    "only Ever One's workloads: {:?}",
                    r.query
                );
                return list(listed.clone());
            }
            if r.path.ends_with("/horizontalpodautoscalers") {
                return list(json!([]));
            }
            if r.path.ends_with("/persistentvolumeclaims") {
                return list(
                    json!([{ "spec": { "resources": { "requests": { "storage": "5Gi" } } } }]),
                );
            }
            None
        });
        let client = super::Client::new(reqwest::Client::new(), fake.serve().await, "t");
        let place = |quota: bool, managed: bool| super::Place {
            client: client.clone(),
            settings: super::ClusterSettings {
                limit_range: true,
                quota,
                ..super::ClusterSettings::default()
            },
            cx: super::standard::Context::new(ns.clone(), super::owner(&subject)),
            managed,
        };
        let workload: Workload = serde_json::from_value(json!({ "processes": [{
            "name": "web", "replicas": 1, "resources": { "cpu_millis": 250, "memory_mib": 256 },
            "image": { "registry": "r.test", "repository": "w",
                       "digest": format!("sha256:{}", "a".repeat(64)) } }] }))
        .unwrap();
        let on = place(true, true);
        let objects = super::render(&workload, &on.cx).unwrap();
        let quota_path = format!("/api/v1/namespaces/{ns}/resourcequotas/ever-one-default");
        let written = |fake: &FakeApiServer| {
            fake.take()
                .into_iter()
                .filter(|c| c.path == quota_path)
                .map(|c| (c.method.to_string(), c.json()))
                .collect::<Vec<_>>()
        };
        let mib = 1024 * 1024;
        let memory = |mi: u64| {
            let bytes = mi * mib;
            format!("{}Mi", (bytes + bytes.div_ceil(5)).div_ceil(mib))
        };

        super::ensure_quota(&on, Some(&objects)).await.unwrap();
        let applied = written(&fake);
        assert_eq!(applied.len(), 1, "{applied:?}");
        let hard = &applied[0].1["spec"]["hard"];
        // res_2: 200m x 2 pods; res_1: max(running 2000m x 2, rendered 250m x 2).
        assert_eq!(hard["limits.cpu"], "5280m", "{hard}");
        assert_eq!(hard["limits.memory"], memory(256 + 4096).as_str(), "{hard}");
        assert_eq!(hard["pods"], "5", "{hard}");
        assert_eq!(hard["persistentvolumeclaims"], "1");
        assert_eq!(hard["requests.storage"], "5120Mi");

        // Destroyed: only res_2 (and the claim) counts.
        super::ensure_quota(&on, None).await.unwrap();
        let after = written(&fake);
        assert_eq!(after[0].1["spec"]["hard"]["limits.cpu"], "480m");
        assert_eq!(after[0].1["spec"]["hard"]["pods"], "3");

        // Quota off: the one Ever One wrote goes; a prepared namespace gets nothing.
        super::ensure_quota(&place(false, true), Some(&objects))
            .await
            .unwrap();
        assert_eq!(
            written(&fake)
                .iter()
                .map(|(m, _)| m.as_str())
                .collect::<Vec<_>>(),
            ["DELETE"]
        );
        super::ensure_quota(&place(true, false), Some(&objects))
            .await
            .unwrap();
        assert!(
            fake.take().is_empty(),
            "nothing is written to a prepared namespace"
        );
    }

    /// Spec 035 / H14: an operator's `Cluster` counts into One's own quota, its claim
    /// included and a claim it already made not twice; in a namespace the team prepared, a quota
    /// just below the database's storage refuses it at plan, by name, and room enough (or a
    /// `Cluster` already holding its claim) passes.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one stand-in: One's quota, then a team's quota short, roomy and already used"
    )]
    async fn an_operators_database_fits_the_namespace_quota() {
        use std::sync::{Arc, Mutex};

        use axum::http::{Method, StatusCode};
        use ever_one_deploy_api::workload_target::TargetError;
        use ever_one_k8s_apply::testing::FakeApiServer;
        use ever_one_k8s_render::names;

        let subject = Subject::new(ever_one_core::WorkspaceId::new(), "prj_1", "env_1", "res_1");
        let ns = names::namespace_name("prj_1", "env_1", None, None);
        let workload = Workload {
            cluster_objects: vec![json!({
                "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
                "metadata": { "name": "main" },
                "spec": { "instances": 1, "storage": { "size": "3Gi" },
                          "resources": { "limits": { "cpu": "500m", "memory": "512Mi" } } } })],
            ..Workload::default()
        };
        // What the stand-in lists: claims and the team's quotas, set per case.
        let claims = Arc::new(Mutex::new(json!([])));
        let quotas = Arc::new(Mutex::new(json!([])));
        let fake = FakeApiServer::new();
        let (c, q) = (claims.clone(), quotas.clone());
        fake.answer_with(move |r| {
            let list = |items: serde_json::Value| {
                Some((StatusCode::OK, json!({ "items": items, "metadata": {} })))
            };
            if r.method != Method::GET {
                return None;
            }
            if r.path.ends_with("/persistentvolumeclaims") {
                return list(c.lock().unwrap().clone());
            }
            if r.path.ends_with("/resourcequotas") {
                return list(q.lock().unwrap().clone());
            }
            if r.path.ends_with("/deployments") || r.path.ends_with("/horizontalpodautoscalers") {
                return list(json!([]));
            }
            if r.path.ends_with("/clusters") {
                // Another resource's database in the namespace, and this one's as it runs now.
                return list(json!([
                    { "metadata": { "name": "logs", "labels": { names::label::RESOURCE: "res_2" } },
                      "spec": { "instances": 1, "storage": { "size": "1Gi" },
                                "resources": { "limits": { "cpu": "250m", "memory": "256Mi" } } } },
                    { "metadata": { "name": "main",
                                    "labels": { names::label::RESOURCE: names::label_value("res_1") } },
                      "spec": { "instances": 1, "storage": { "size": "3Gi" } } }]));
            }
            None
        });
        let client = super::Client::new(reqwest::Client::new(), fake.serve().await, "t");
        let place = |managed: bool| super::Place {
            client: client.clone(),
            settings: super::ClusterSettings {
                limit_range: true,
                quota: true,
                ..super::ClusterSettings::default()
            },
            cx: super::standard::Context::new(ns.clone(), super::owner(&subject)),
            managed,
        };
        let objects = super::render(&workload, &place(true).cx).unwrap();
        let quota_path = format!("/api/v1/namespaces/{ns}/resourcequotas/ever-one-default");

        // One's own quota: the claim and its storage, the instance and its Job pod.
        *claims.lock().unwrap() = json!([
            { "metadata": { "labels": { "cnpg.io/cluster": "main" } },
              "spec": { "resources": { "requests": { "storage": "3Gi" } } } }]);
        super::ensure_quota(&place(true), Some(&objects))
            .await
            .unwrap();
        let written: Vec<serde_json::Value> = fake
            .take()
            .into_iter()
            .filter(|c| c.path == quota_path && c.method != Method::GET)
            .map(|c| c.json())
            .collect();
        let hard = &written[0]["spec"]["hard"];
        // Its claim (not twice) and the other database's; four pods and a fifth more.
        assert_eq!(hard["persistentvolumeclaims"], "2", "{hard}");
        assert_eq!(hard["requests.storage"], "4096Mi", "{hard}");
        assert_eq!(hard["pods"], "5", "{hard}");

        // A team's quota just below the storage: refused at plan, by name.
        *claims.lock().unwrap() = json!([]);
        *quotas.lock().unwrap() = json!([{ "metadata": { "name": "team-limits" },
            "spec": { "hard": { "requests.storage": "4Gi" } },
            "status": { "used": { "requests.storage": "2Gi" } } }]);
        let Err(TargetError::Invalid(why)) = super::quota_room(&place(false), &objects).await
        else {
            panic!("a quota below the database's storage is refused");
        };
        assert!(
            why.starts_with("quota_too_small:")
                && why.contains("`team-limits` `requests.storage`: 2048Mi left, 3072Mi needed"),
            "{why}"
        );
        // Room enough passes; so does a `Cluster` that holds its claim already.
        *quotas.lock().unwrap() = json!([{ "metadata": { "name": "team-limits" },
            "spec": { "hard": { "requests.storage": "10Gi" } },
            "status": { "used": { "requests.storage": "2Gi" } } }]);
        super::quota_room(&place(false), &objects).await.unwrap();
        *quotas.lock().unwrap() = json!([{ "metadata": { "name": "team-limits" },
            "spec": { "hard": { "requests.storage": "1Gi" } }, "status": { "used": {} } }]);
        *claims.lock().unwrap() =
            json!([{ "metadata": { "labels": { "cnpg.io/cluster": "main" } } }]);
        super::quota_room(&place(false), &objects).await.unwrap();
        // One's own namespace is never checked against itself.
        super::quota_room(&place(true), &objects).await.unwrap();
    }

    /// Spec 028 (H21): `http_call` goes to the process's `Service` port through the API
    /// server's proxy, with the request's method, path and body, and answers what the process
    /// answered; a process that does not run here, or a port it does not open to other
    /// processes, is refused by name before any proxied call. Control: the proxied path is the
    /// only call besides the `Service` lookups.
    #[tokio::test]
    async fn a_process_is_called_through_the_api_servers_service_proxy() {
        use std::sync::Arc;

        use axum::http::StatusCode;
        use ever_one_deploy_api::workload_target::{
            HttpRequest, TargetCx, TargetError, TargetKind, TargetRow, WorkloadTarget,
        };
        use ever_one_k8s_apply::testing::FakeApiServer;
        use ever_one_k8s_render::names;

        let subject = Subject::new(ever_one_core::WorkspaceId::new(), "prj_1", "env_1", "res_1");
        let ns = names::namespace_name("prj_1", "env_1", None, None);
        let service = names::child_name(&names::resource_name("res_1"), "web");
        let fake = FakeApiServer::new();
        let (services, proxied) = (
            format!("/api/v1/namespaces/{ns}/services/{service}"),
            format!("/api/v1/namespaces/{ns}/services/{service}:http/proxy/ready"),
        );
        let (lookup, call) = (services.clone(), proxied.clone());
        fake.answer_with(move |r| {
            if r.path == lookup {
                Some((
                    StatusCode::OK,
                    json!({ "spec": { "ports": [{ "name": "http", "port": 8080 }] } }),
                ))
            } else if r.path == call {
                Some((StatusCode::OK, json!({ "ready": true })))
            } else if r.path.contains("/services/") {
                Some((StatusCode::NOT_FOUND, json!({ "kind": "Status" })))
            } else {
                None
            }
        });
        let adapter = super::KubernetesTarget::new(Arc::new(OneServer(fake.serve().await)));
        let target = TargetRow::new("tgt_1", TargetKind::Kubernetes, "c");
        let request = |path: &str| HttpRequest {
            method: "POST".into(),
            path: path.into(),
            headers: vec![("x-smoke".into(), "1".into())],
            body: b"ping".to_vec(),
        };
        let cx = TargetCx::new();
        let answer = adapter
            .http_call(&cx, &target, &subject, "web", "http", request("ready"))
            .await
            .unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&answer.body).unwrap(),
            json!({ "ready": true })
        );
        let calls = fake.take();
        assert_eq!(
            calls
                .iter()
                .map(|c| (c.method.as_str(), c.path.as_str()))
                .collect::<Vec<_>>(),
            [("GET", services.as_str()), ("POST", proxied.as_str())]
        );
        assert_eq!(calls[1].body, b"ping");

        let gone = adapter
            .http_call(&cx, &target, &subject, "worker", "http", request("/ready"))
            .await;
        assert!(
            matches!(&gone, Err(TargetError::Invalid(w)) if w.contains("does not run")),
            "{gone:?}"
        );
        let closed = adapter
            .http_call(&cx, &target, &subject, "web", "admin", request("/ready"))
            .await;
        assert!(
            matches!(&closed, Err(TargetError::Invalid(w)) if w.contains("no port")),
            "{closed:?}"
        );
        assert!(
            fake.take()
                .iter()
                .all(|c| c.method == "GET" && !c.path.contains("/proxy")),
            "nothing is proxied for a refused call"
        );
    }

    /// A singleton's replace is said before the deploy; its first start, and any other process's
    /// replace, are not (the control).
    #[test]
    fn a_singleton_replace_is_said_before_the_deploy() {
        let workload = |digest: char, singleton: bool| -> Workload {
            serde_json::from_value(json!({ "processes": [
                { "name": "queue", "replicas": 1, "singleton": singleton,
                  "image": { "registry": "r.test", "repository": "q",
                             "digest": format!("sha256:{}", digest.to_string().repeat(64)) } },
                { "name": "web", "replicas": 1,
                  "image": { "registry": "r.test", "repository": "w",
                             "digest": format!("sha256:{}", digest.to_string().repeat(64)) } }
            ] }))
            .unwrap()
        };
        let subject = Subject::new(ever_one_core::WorkspaceId::new(), "prj_1", "env_1", "res_1");
        let running = |w: &Workload| Observed {
            processes: w
                .processes
                .iter()
                .map(|p| ProcessObserved {
                    name: p.name.clone(),
                    spec_hash: Some("an-older-definition".into()),
                    template_hash: Some("an-older-template".into()),
                    desired_replicas: 1,
                    ready_replicas: 1,
                    previous: None,
                    image_digest: Some(format!("sha256:{}", "a".repeat(64))),
                    restarts: 0,
                    last_exit: None,
                    state: ProcessState::Running,
                    conditions: Vec::new(),
                })
                .collect(),
            ..Observed::absent(subject.clone())
        };
        let plan_of = |w: &Workload, observed: &Observed| {
            let mut plan = Plan::diff(w, observed);
            warn_stop_first(w, &mut plan);
            plan
        };

        let next = workload('b', true);
        let plan = plan_of(&next, &running(&next));
        let said: Vec<&String> = plan
            .warnings
            .iter()
            .filter(|w| w.contains("singleton"))
            .collect();
        assert_eq!(said.len(), 1, "{:?}", plan.warnings);
        assert!(said[0].starts_with("`queue` is a singleton"), "{said:?}");

        let first = plan_of(&next, &Observed::absent(subject.clone()));
        assert!(
            first.warnings.iter().all(|w| !w.contains("singleton")),
            "nothing runs yet: {:?}",
            first.warnings
        );
        let rolled = workload('b', false);
        let plan = plan_of(&rolled, &running(&rolled));
        assert!(
            plan.warnings.iter().all(|w| !w.contains("singleton")),
            "{:?}",
            plan.warnings
        );
    }

    /// What the server adds does not count as drift; a changed or missing field written by
    /// Ever One does, and so does a list of another length.
    #[test]
    fn drift_is_a_field_ever_one_wrote_that_changed() {
        let desired =
            json!({ "spec": { "replicas": 1, "ports": [{ "name": "http", "port": 8080 }] } });
        let defaulted = json!({ "spec": { "replicas": 1, "revisionHistoryLimit": 10,
                                          "ports": [{ "name": "http", "port": 8080, "protocol": "TCP" }] },
                                "status": { "readyReplicas": 1 } });
        assert_eq!(drifted(&defaulted, &desired), None);
        let scaled =
            json!({ "spec": { "replicas": 2, "ports": [{ "name": "http", "port": 8080 }] } });
        assert_eq!(drifted(&scaled, &desired).as_deref(), Some("spec.replicas"));
        let more = json!({ "spec": { "replicas": 1, "ports": [{ "name": "http", "port": 8080 }, { "name": "x", "port": 1 }] } });
        assert_eq!(drifted(&more, &desired).as_deref(), Some("spec.ports"));
        // Fields are looked at in name order: the first missing one is named.
        assert_eq!(
            drifted(&json!({ "spec": {} }), &desired).as_deref(),
            Some("spec.ports")
        );
        let renamed =
            json!({ "spec": { "replicas": 1, "ports": [{ "name": "web", "port": 8080 }] } });
        assert_eq!(
            drifted(&renamed, &desired).as_deref(),
            Some("spec.ports[0].name")
        );
        // An empty list the server does not store is no drift.
        assert_eq!(
            drifted(
                &json!({ "spec": { "replicas": 1, "ports": [{ "name": "http", "port": 8080 }] } }),
                &json!({ "spec": { "replicas": 1, "tolerations": [] } })
            ),
            None
        );
        assert!(is_paused(
            &json!({ "metadata": { "annotations": { "one.ever.co/paused": "true" } } })
        ));
        assert!(!is_paused(
            &json!({ "metadata": { "annotations": { "one.ever.co/paused": "false" } } })
        ));
    }

    /// Spec 089 / H68 decision 12: a workload's own policy for its helpers is in its inventory
    /// like every object it renders, so the prune deletes it when the last helper goes (the next
    /// render holds it no more) and when the workload goes (a destroy keeps nothing); a workload
    /// that never had a helper never wrote one.
    #[test]
    fn a_helpers_policy_goes_with_the_last_helper_and_with_the_app() {
        use std::collections::BTreeSet;

        use ever_one_k8s_render::standard::{Context, Owner, reach_policy_name, render};

        let cx = Context::new(
            "ever-prj-1-env-1",
            Owner {
                workspace: "ws_1".into(),
                project: "prj_1".into(),
                environment: "env_1".into(),
                resource: "res_shop".into(),
                instance: None,
            },
        );
        let image = json!({ "registry": "ghcr.io", "repository": "acme/shop",
                            "digest": format!("sha256:{}", "c".repeat(64)) });
        let shop = |helper: bool| -> Workload {
            let mut processes = vec![
                json!({ "name": "web", "image": image, "ports": [{ "name": "http", "port": 3000 }] }),
            ];
            if helper {
                processes.push(json!({ "name": "search", "image": image, "reach": "app",
                                       "ports": [{ "name": "http", "port": 7700 }] }));
            }
            serde_json::from_value(json!({ "processes": processes })).unwrap()
        };
        let inventory = |w: &Workload| -> BTreeSet<Entry> {
            render(w, &cx)
                .unwrap()
                .objects()
                .iter()
                .map(Entry::of)
                .collect()
        };
        let policy = Entry {
            api_version: "networking.k8s.io/v1".into(),
            kind: "NetworkPolicy".into(),
            name: reach_policy_name(&cx),
        };
        let (with, without) = (inventory(&shop(true)), inventory(&shop(false)));
        assert!(with.contains(&policy), "{with:?}");
        assert!(!without.contains(&policy), "{without:?}");
        // What the prune deletes: the inventory less what the next apply keeps (nothing, for a
        // destroy).
        assert!(with.difference(&without).any(|e| *e == policy));
        assert!(with.difference(&BTreeSet::new()).any(|e| *e == policy));
        assert_eq!(
            policy.path("ever-prj-1-env-1").as_deref(),
            Some(&*format!(
                "/apis/networking.k8s.io/v1/namespaces/ever-prj-1-env-1/networkpolicies/{}",
                reach_policy_name(&cx)
            ))
        );
    }

    /// Whether `policy` selects a pod labelled `labels`, for what comes in and what goes out.
    fn selects(policy: &serde_json::Value, labels: &serde_json::Value) -> bool {
        let spec = &policy["spec"];
        let selector = &spec["podSelector"];
        spec["policyTypes"] == json!(["Ingress", "Egress"])
            && selector["matchLabels"]
                .as_object()
                .is_none_or(|m| m.iter().all(|(k, v)| labels.get(k) == Some(v)))
            && selector["matchExpressions"].as_array().is_none_or(|all| {
                all.iter().all(|e| {
                    let held = labels.get(e["key"].as_str().unwrap()).is_some();
                    match e["operator"].as_str().unwrap() {
                        "Exists" => held,
                        "DoesNotExist" => !held,
                        other => panic!("operator {other}"),
                    }
                })
            })
    }

    /// Spec 089 / H68 decision 12: a pod no policy selects is open to the whole cluster, so at
    /// every moment of every apply and destroy some policy selects each pod a Deployment ever
    /// started: when the last helper loses `reach`, when the helper is removed and when the app
    /// is, though the workload's own policy is pruned each time and old pods may still run (here
    /// they all do, for good). The namespace has its two policies before the first workload,
    /// helper or not, and nothing deletes them.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one scenario: a helper comes and goes three ways on one stand-in"
    )]
    async fn no_pod_is_ever_without_a_policy() {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        use axum::http::{Method, StatusCode};
        use ever_one_deploy_api::workload_target::{
            IdempotencyKey, TargetCx, TargetKind, TargetRow, WorkloadTarget,
        };
        use ever_one_k8s_apply::testing::FakeApiServer;
        use ever_one_k8s_render::standard::{Context, reach_policy_name};
        use ever_one_k8s_render::{names, policy};

        let subject = Subject::new(ever_one_core::WorkspaceId::new(), "prj_1", "env_1", "res_1");
        let ns = names::namespace_name("prj_1", "env_1", None, None);
        let policies = format!("/apis/networking.k8s.io/v1/namespaces/{ns}/networkpolicies/");
        let own = format!(
            "{policies}{}",
            reach_policy_name(&Context::new(ns.clone(), super::owner(&subject)))
        );
        let namespace_own = [policy::REACH_NETWORK_POLICY, policy::NETWORK_POLICY]
            .map(|name| format!("{policies}{name}"));

        // A stand-in that holds what it is given.
        let fake = FakeApiServer::new();
        let held: Arc<Mutex<BTreeMap<String, serde_json::Value>>> = Arc::default();
        let objects = held.clone();
        fake.answer_with(move |r| {
            let mut objects = objects.lock().unwrap();
            let found = if r.method == Method::PATCH {
                objects.insert(r.path.clone(), r.json());
                Some(r.json())
            } else if r.method == Method::DELETE {
                objects.remove(&r.path)
            } else {
                objects.get(&r.path).cloned()
            };
            Some(found.map_or_else(
                || (StatusCode::NOT_FOUND, json!({ "kind": "Status" })),
                |object| (StatusCode::OK, object),
            ))
        });
        let adapter = super::KubernetesTarget::new(Arc::new(OneServer(fake.serve().await)));
        let target = TargetRow::new("tgt_1", TargetKind::Kubernetes, "c");

        let image = json!({ "registry": "ghcr.io", "repository": "acme/shop",
                            "digest": format!("sha256:{}", "c".repeat(64)) });
        let web = json!({ "name": "web", "image": image,
                          "ports": [{ "name": "http", "port": 3000 }] });
        let search = json!({ "name": "search", "image": image,
                             "ports": [{ "name": "http", "port": 7700 }] });
        let mut helper = search.clone();
        helper["reach"] = json!("app");
        let app = |processes: &[&serde_json::Value]| -> Option<Workload> {
            Some(serde_json::from_value(json!({ "processes": processes })).unwrap())
        };
        let steps = [
            ("no helper", app(&[&web]), false),
            ("a helper", app(&[&web, &helper]), true),
            ("reach removed from it", app(&[&web, &search]), false),
            ("a helper again", app(&[&web, &helper]), true),
            ("the helper removed", app(&[&web]), false),
            ("and once more a helper", app(&[&web, &helper]), true),
            ("the app removed", None, false),
        ];
        let mut live: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        let mut pods: Vec<serde_json::Value> = Vec::new();
        for (i, (step, workload, with_own)) in steps.iter().enumerate() {
            let key = IdempotencyKey::derived(&format!("k{i}"));
            match workload {
                Some(workload) => {
                    let plan = Plan::diff(workload, &Observed::absent(subject.clone()));
                    let applied = adapter
                        .apply(&TargetCx::new(), &target, &plan, key)
                        .await
                        .unwrap();
                    assert!(!applied.replayed, "{step}");
                }
                None => adapter
                    .destroy(&TargetCx::new(), &target, &subject, key)
                    .await
                    .unwrap(),
            }
            for call in fake.take() {
                if call.method == Method::PATCH && call.path.starts_with(&policies) {
                    live.insert(call.path.clone(), call.json());
                } else if call.method == Method::DELETE {
                    assert!(!namespace_own.contains(&call.path), "{step}: {}", call.path);
                    live.remove(&call.path);
                } else if call.method == Method::PATCH && call.path.contains("/deployments/") {
                    pods.push(call.json()["spec"]["template"]["metadata"]["labels"].clone());
                }
                for pod in &pods {
                    assert!(
                        live.values().any(|p| selects(p, pod)),
                        "{step}: after {} {} no policy selects {pod}",
                        call.method,
                        call.path
                    );
                }
            }
            for path in &namespace_own {
                assert!(live.contains_key(path), "{step}: {path}");
            }
            assert_eq!(live.contains_key(&own), *with_own, "{step}");
            assert_eq!(
                live.len(),
                2 + usize::from(*with_own),
                "{step}: {:?}",
                live.keys()
            );
        }
        assert!(
            pods.iter()
                .any(|p| p.get(names::label::REACH).is_some_and(|v| v == "app")),
            "helpers ran"
        );
        // The control: without the namespace's policy for them, the helpers left behind are
        // selected by nothing.
        live.remove(&namespace_own[0]);
        for pod in &pods {
            assert_eq!(
                live.values().any(|p| selects(p, pod)),
                pod.get(names::label::REACH).is_none(),
                "{pod}"
            );
        }
    }

    /// The inventory survives its journal: one object a line, nothing else read back.
    #[test]
    fn an_inventory_is_one_object_a_line() {
        let entry = |kind: &str, name: &str| Entry {
            api_version: "apps/v1".into(),
            kind: kind.into(),
            name: name.into(),
        };
        let inventory = [
            entry("Deployment", "res-web"),
            entry("Deployment", "res-worker"),
        ]
        .into_iter()
        .collect();
        let text = inventory_lines(&inventory);
        assert_eq!(
            text,
            "apps/v1 Deployment res-web\napps/v1 Deployment res-worker"
        );
        assert_eq!(parse_inventory(&text), inventory);
        assert!(parse_inventory("apps/v1 Deployment\n\nnot an entry at all here").is_empty());
        assert_eq!(
            entry("Deployment", "res-web").path("shop").as_deref(),
            Some("/apis/apps/v1/namespaces/shop/deployments/res-web")
        );
    }
}
