//! Attached clusters as a **discovery source** (spec 080 / H59 decision 14):
//! source kind `kubernetes`, one place per attached cluster of the workspace.
//!
//! A scan is **read-only list calls** through the cluster's pinned, sealed connection
//! ([`connection::for_cluster`]): never a write, never a watch, never a read of a Secret's data,
//! a `ConfigMap` or a pod. Five resource families:
//!
//! | Family | Lists | Items |
//! |---|---|---|
//! | `k8s.workloads` | `Deployments`, `StatefulSets`, `DaemonSets` | `k8s.workload`, and a `database` for a workload whose images the signature table knows as one |
//! | `k8s.releases` | Secrets labelled `owner=helm`, **metadata only** | `k8s.release` (from the labels) |
//! | `k8s.routes` | `Ingresses`, `HTTPRoutes` (when the cluster serves the Gateway API), Services (links only) | `k8s.route` |
//! | `k8s.jobs` | `CronJobs` | `k8s.job` |
//! | `k8s.claims` | `PersistentVolumeClaims` | `k8s.claim` |
//!
//! **Each collection is its own probe** (`<family>.<collection>`, `k8s.workloads.deployments`),
//! so a list the credential cannot make never ages what another list saw (spec 080 decision 17:
//! an item goes `gone` only after scans in which the probe that reported it ran `ok`). Each list
//! is tried cluster-wide first. The published access ([`crate::rbac`]) reads workloads only inside
//! the namespaces Ever One works in, so a cluster-wide list the credential may not make is tried
//! again in those namespaces (the prepared ones, or the ones labelled `one.ever.co/managed`),
//! **as another probe** (`….namespaced`): what was seen cluster-wide never ages from a read of a
//! few namespaces. A namespace read that could not read every namespace reports `failed` (what
//! the others hold is unknown, so nothing of it ages); a list the credential may make nowhere is
//! `skipped` with the reason; a list cut short (more objects, or more namespaces, than are read)
//! marks the inventory `truncated`. Bounded: at most [`MAX_OBJECTS`] objects a collection, at most
//! [`MAX_NAMESPACES`] namespaces, 32 MiB an answer, and the scan's time budget (20 s unless the
//! request says otherwise).
//!
//! **Adopting changes nothing**: the plan offers `status` only for these kinds, and says
//! why ([`VERBS_NOTE`]); `status` is one more read of the object. No label is written to the
//! cluster.

mod map;
#[cfg(test)]
mod tests;

use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_discovery_api::inventory::{Item, MAX_KEY, ProbeReport, ProbeStatus, key_of};
use ever_one_discovery_api::{
    Action, DiscoverySource, Inventory, ItemKinds, KindSpec, Refiner as _, ScanRequest,
    SourceError, SourceRef, Verb, kinds,
};
use ever_one_k8s_apply::{Client, KubeError, Listed};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::store::{self, Cluster};
use crate::{Deps, connection, sweep};

pub(crate) use map::{CLAIM, JOB, RELEASE, ROUTE, WORKLOAD};

/// The source kind.
pub(crate) const KIND: &str = "kubernetes";

/// Why an adopted cluster item answers to `status` only, as a plan shows it.
pub(crate) const VERBS_NOTE: &str = "control of cluster workloads comes with the Kubernetes target";

/// The scan's budget when the request names none.
const DEFAULT_BUDGET: Duration = Duration::from_secs(20);
/// The longest budget a request may ask for.
const MAX_BUDGET: Duration = Duration::from_secs(60);
/// How long `status` may take.
const STATUS_TIMEOUT: Duration = Duration::from_secs(20);
/// The most objects read from one collection.
pub(crate) const MAX_OBJECTS: usize = 2_000;
/// The most release records read (a release keeps up to ten revisions).
const MAX_RECORDS: usize = 5_000;
/// The most namespaces a forbidden cluster-wide list is tried again in.
pub(crate) const MAX_NAMESPACES: usize = 50;
/// The query that finds the namespaces Ever One manages.
pub(crate) const MANAGED_NAMESPACES: &str = "labelSelector=one.ever.co%2Fmanaged%3Dtrue";
/// The suffix of a probe that read its collection namespace by namespace.
pub(crate) const NAMESPACED: &str = "namespaced";

/// The item kinds this source reports (registered into the [`ItemKinds`] slot).
pub(crate) const KINDS: &[KindSpec] = &[
    KindSpec {
        id: WORKLOAD,
        title: "Workload",
        plural: "Workloads",
        description: "A Deployment, StatefulSet or DaemonSet of an attached Kubernetes cluster.",
        adoptable: true,
        verbs: &[Verb::Status, Verb::Logs, Verb::Restart],
        summary: &["namespace", "images"],
    },
    KindSpec {
        id: RELEASE,
        title: "Helm release",
        plural: "Helm releases",
        description: "A release installed with Helm, read from the labels of its release record.",
        adoptable: true,
        verbs: &[Verb::Status],
        summary: &["namespace", "chart"],
    },
    KindSpec {
        id: ROUTE,
        title: "Cluster route",
        plural: "Cluster routes",
        description: "An Ingress or an HTTPRoute: hosts, paths and the workloads behind them.",
        adoptable: true,
        verbs: &[Verb::Status],
        summary: &["hosts", "namespace"],
    },
    KindSpec {
        id: JOB,
        title: "Cluster schedule",
        plural: "Cluster schedules",
        description: "A CronJob: something the cluster runs on a schedule.",
        adoptable: true,
        verbs: &[Verb::Status],
        summary: &["schedule", "namespace"],
    },
    KindSpec {
        id: CLAIM,
        title: "Volume claim",
        plural: "Volume claims",
        description: "A PersistentVolumeClaim: storage a workload mounts.",
        adoptable: false,
        verbs: &[],
        summary: &["size", "storage_class"],
    },
];

/// Registers [`KINDS`].
pub(crate) fn register_kinds(registry: &ItemKinds) {
    for spec in KINDS {
        registry.register(*spec);
    }
}

/// One collection a probe lists.
#[derive(Debug)]
pub(crate) struct Resource {
    /// `/apis/apps/v1`, `/api/v1`.
    base: &'static str,
    plural: &'static str,
    /// How a person names it (`deployments.apps`).
    label: &'static str,
    /// The object kind (`Deployment`).
    object_kind: &'static str,
    /// Asks for metadata only: the objects' data never leaves the cluster.
    metadata_only: bool,
    query: &'static str,
}

const fn resource(
    base: &'static str,
    plural: &'static str,
    label: &'static str,
    object_kind: &'static str,
) -> Resource {
    Resource {
        base,
        plural,
        label,
        object_kind,
        metadata_only: false,
        query: "",
    }
}

const DEPLOYMENTS: Resource = resource(
    "/apis/apps/v1",
    "deployments",
    "deployments.apps",
    "Deployment",
);
const STATEFULSETS: Resource = resource(
    "/apis/apps/v1",
    "statefulsets",
    "statefulsets.apps",
    "StatefulSet",
);
const DAEMONSETS: Resource = resource(
    "/apis/apps/v1",
    "daemonsets",
    "daemonsets.apps",
    "DaemonSet",
);
/// Helm's release records: Secrets labelled `owner=helm`, metadata only.
pub(crate) const RELEASE_RECORDS: Resource = Resource {
    base: "/api/v1",
    plural: "secrets",
    label: "secrets (Helm release records, labels only)",
    object_kind: "Secret",
    metadata_only: true,
    query: "labelSelector=owner%3Dhelm",
};
const INGRESSES: Resource = resource(
    "/apis/networking.k8s.io/v1",
    "ingresses",
    "ingresses.networking.k8s.io",
    "Ingress",
);
const HTTP_ROUTES: Resource = resource(
    "/apis/gateway.networking.k8s.io/v1",
    "httproutes",
    "httproutes.gateway.networking.k8s.io",
    "HTTPRoute",
);
const SERVICES: Resource = resource("/api/v1", "services", "services", "Service");
const CRON_JOBS: Resource = resource("/apis/batch/v1", "cronjobs", "cronjobs.batch", "CronJob");
const CLAIMS: Resource = resource(
    "/api/v1",
    "persistentvolumeclaims",
    "persistentvolumeclaims",
    "PersistentVolumeClaim",
);

/// What a scan knows of a cluster before it reads.
#[derive(Debug, Clone, Default)]
pub(crate) struct Place {
    /// The namespaces a person prepared (namespace scope `precreated`): where a forbidden
    /// cluster-wide list is tried again. Empty: the namespaces labelled `one.ever.co/managed`.
    pub(crate) precreated: Vec<String>,
    /// The API groups discovery found; empty when it has not run (every list is tried).
    pub(crate) groups: Vec<String>,
}

impl Place {
    fn of(cluster: &Cluster) -> Self {
        Self {
            precreated: if cluster.namespace_scope == "precreated" {
                cluster.precreated_namespaces.clone()
            } else {
                Vec::new()
            },
            groups: cluster.facts().map(|f| f.groups).unwrap_or_default(),
        }
    }

    fn serves(&self, group: &str) -> bool {
        self.groups.is_empty() || self.groups.iter().any(|g| g == group)
    }
}

/// A namespace or object name that can go into a path as it is: a DNS name (lower-case letters,
/// digits, `-` and `.`, starting with a letter or a digit), so never `.` or `..`.
fn plain_name(name: &str) -> bool {
    name.len() <= 253
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

/// The namespaces a forbidden cluster-wide list is tried again in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Namespaces {
    names: Vec<String>,
    /// More namespaces exist than are read.
    more: bool,
}

/// How a collection was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// One list of the whole cluster.
    Cluster,
    /// Namespace by namespace: `readable` of `listed` answered; `more` exist than were listed.
    Namespaces {
        readable: usize,
        listed: usize,
        more: bool,
    },
}

/// Why the Services could not be listed at all, or not all of them this time ([`Services`]).
#[derive(Debug)]
enum Unlisted {
    /// The credential may list them nowhere.
    Forbidden,
    /// The API server failed the list, or was not reached.
    Failed(String),
    /// The scan's budget ran out.
    TimedOut,
}

/// The Services, read once per scan ([`read_services`]).
#[derive(Debug)]
struct Services {
    /// What was listed (nothing when the list could not be made).
    listed: Vec<map::Service>,
    /// Where they were read whole.
    whole: map::ServicesRead,
    /// Why they could not be listed at all, or why a namespace's were not this time (what the
    /// others listed is in `listed`).
    unlisted: Option<Unlisted>,
    /// The read as a probe's line, which the place carries when they were not read whole.
    report: ProbeReport,
}

/// What reading one collection gave.
#[derive(Debug)]
enum Read {
    /// The objects; `cut` when there were more than were read; `missed` when a namespace of a
    /// namespace-by-namespace read of the Services was not read this time (it was not
    /// forbidden).
    Listed {
        objects: Vec<Value>,
        cut: bool,
        reach: Reach,
        missed: Option<Missed>,
    },
    /// The credential may make this list nowhere.
    Forbidden,
    /// The API server failed the list, or was not reached (`unreachable`).
    Failed { reason: String, unreachable: bool },
    /// The scan's budget ran out.
    TimedOut,
}

/// What a line says when the scan's budget ran out.
const TIMED_OUT: &str = "the scan's time budget ran out";

/// Why namespaces of a namespace-by-namespace read of the Services were not read this time: the
/// first namespace whose list failed, and whether the budget ran out before the read was done (both
/// are said). Each such namespace counts as one not readable.
#[derive(Debug, Default)]
struct Missed {
    /// The first failure: why, and whether the API server was not reached.
    failed: Option<(String, bool)>,
    /// The scan's budget ran out before every namespace was read.
    timed_out: bool,
}

impl Missed {
    /// Whether a namespace was missed.
    fn any(&self) -> bool {
        self.failed.is_some() || self.timed_out
    }

    /// Why, in words: the failure, then the budget.
    fn reasons(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some((reason, _)) = &self.failed {
            out.push(reason.clone());
        }
        if self.timed_out {
            out.push(TIMED_OUT.to_owned());
        }
        out
    }

    /// The whole read, when no namespace was read: the failure (saying the budget ran out too,
    /// when it did), else the budget.
    fn whole(self) -> Read {
        let reason = self.reasons().join("; ");
        match self.failed {
            Some((_, unreachable)) => Read::Failed {
                reason,
                unreachable,
            },
            None => Read::TimedOut,
        }
    }
}

/// Why a list failed, in words, and whether the API server was not reached.
fn failure(e: &KubeError, label: &str) -> (String, bool) {
    match e {
        KubeError::Transport(_) => ("the API server was not reached".into(), true),
        KubeError::Status { status, .. } => (
            format!(
                "the API server answered {} listing {label}",
                status.as_u16()
            ),
            false,
        ),
        KubeError::Invalid(why) => (format!("listing {label}: {why}"), false),
    }
}

fn failed(e: &KubeError, label: &str) -> Read {
    let (reason, unreachable) = failure(e, label);
    Read::Failed {
        reason,
        unreachable,
    }
}

fn forbidden(e: &KubeError) -> bool {
    e.status().is_some_and(|s| s.as_u16() == 403)
}

/// Only what a metadata-only reader may keep: the namespace, the name and the labels.
fn metadata_of(object: &Value) -> Value {
    json!({ "metadata": {
        "namespace": object.pointer("/metadata/namespace"),
        "name": object.pointer("/metadata/name"),
        "labels": object.pointer("/metadata/labels"),
    } })
}

/// What a reader keeps of the objects it listed: a metadata-only reader keeps the metadata only
/// (whatever the API server sent).
fn kept(res: &Resource, objects: Vec<Value>) -> Vec<Value> {
    if res.metadata_only {
        objects.iter().map(metadata_of).collect()
    } else {
        objects
    }
}

/// The scan's reader: list calls only, inside the budget.
struct Reader<'a> {
    client: &'a Client,
    place: &'a Place,
    deadline: Instant,
    /// Where a forbidden cluster-wide list is tried again (read once, when first needed; a
    /// lookup that failed is not kept, so the next collection asks again).
    namespaces: Option<Namespaces>,
    /// The API server was not reached once: the remaining calls are not made.
    unreachable: bool,
}

impl Reader<'_> {
    /// One list call; `None` when the budget ran out.
    async fn list(
        &mut self,
        path: &str,
        query: &str,
        metadata_only: bool,
        max: usize,
    ) -> Option<Result<Listed, KubeError>> {
        if self.unreachable {
            return Some(Err(KubeError::Transport(
                "the API server was not reached".into(),
            )));
        }
        let left = self.deadline.checked_duration_since(Instant::now())?;
        let client = self.client;
        let call = async move {
            if metadata_only {
                client.list_metadata(path, query, max).await
            } else {
                client.list(path, query, max).await
            }
        };
        let out = tokio::time::timeout(left, call).await.ok();
        if matches!(out, Some(Err(KubeError::Transport(_)))) {
            self.unreachable = true;
        }
        out
    }

    /// The namespaces Ever One works in: the prepared ones, else the ones labelled
    /// `one.ever.co/managed`. A lookup that failed is the collection's failure, never "the
    /// credential may not": it is not kept.
    async fn fallback(&mut self) -> Result<Namespaces, Read> {
        if let Some(known) = &self.namespaces {
            return Ok(known.clone());
        }
        let (found, cut) = if self.place.precreated.is_empty() {
            match self
                .list(
                    "/api/v1/namespaces",
                    MANAGED_NAMESPACES,
                    false,
                    MAX_NAMESPACES,
                )
                .await
            {
                None => return Err(Read::TimedOut),
                Some(Err(e)) => return Err(failed(&e, "namespaces")),
                Some(Ok(listed)) => (
                    listed
                        .items
                        .iter()
                        .filter_map(|n| n.pointer("/metadata/name").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                    listed.cut,
                ),
            }
        } else {
            (self.place.precreated.clone(), false)
        };
        let names: Vec<String> = found.into_iter().filter(|n| plain_name(n)).collect();
        let known = Namespaces {
            more: cut || names.len() > MAX_NAMESPACES,
            names: names.into_iter().take(MAX_NAMESPACES).collect(),
        };
        self.namespaces = Some(known.clone());
        Ok(known)
    }

    /// Reads one collection: cluster-wide, else in the namespaces Ever One works in (`partial`:
    /// keeping what the namespaces listed when one of them fails, for the Services only).
    async fn read(&mut self, res: &Resource, max: usize, partial: bool) -> Read {
        let whole = format!("{}/{}", res.base, res.plural);
        match self.list(&whole, res.query, res.metadata_only, max).await {
            None => Read::TimedOut,
            Some(Ok(listed)) => Read::Listed {
                objects: kept(res, listed.items),
                cut: listed.cut,
                reach: Reach::Cluster,
                missed: None,
            },
            Some(Err(e)) if forbidden(&e) => self.read_in_namespaces(res, max, partial).await,
            Some(Err(e)) => failed(&e, res.label),
        }
    }

    /// Reads one collection namespace by namespace, in the namespaces Ever One works in. A
    /// namespace whose list fails this time, or the budget running out, makes the read that
    /// failure, unless it is `partial`: then that namespace counts as one not readable, with
    /// why, and what the others listed is kept. Only the Services
    /// read so: a partial list of anything else would be its probe's look at the
    /// place, and the next good scan would tell `found` for everything in the namespaces it
    /// missed. When no namespace was read, the read is the failure, or forbidden.
    async fn read_in_namespaces(&mut self, res: &Resource, max: usize, partial: bool) -> Read {
        let namespaces = match self.fallback().await {
            Ok(namespaces) => namespaces,
            Err(read) => return read,
        };
        let mut objects = Vec::new();
        let mut cut = false;
        let mut readable = 0usize;
        let mut missed = Missed::default();
        for ns in &namespaces.names {
            if objects.len() >= max {
                cut = true;
                break;
            }
            let path = format!("{}/namespaces/{ns}/{}", res.base, res.plural);
            match self
                .list(&path, res.query, res.metadata_only, max - objects.len())
                .await
            {
                None if !partial => return Read::TimedOut,
                None => {
                    missed.timed_out = true;
                    break;
                }
                Some(Ok(listed)) => {
                    readable += 1;
                    cut |= listed.cut;
                    objects.extend(listed.items);
                }
                Some(Err(e)) if forbidden(&e) => {}
                Some(Err(e)) if !partial => return failed(&e, res.label),
                Some(Err(e)) => {
                    if missed.failed.is_none() {
                        missed.failed = Some(failure(&e, res.label));
                    }
                }
            }
        }
        if readable == 0 {
            return if missed.any() {
                missed.whole()
            } else {
                Read::Forbidden
            };
        }
        Read::Listed {
            objects: kept(res, objects),
            cut,
            reach: Reach::Namespaces {
                readable,
                listed: namespaces.names.len(),
                more: namespaces.more,
            },
            missed: missed.any().then_some(missed),
        }
    }
}

/// What one collection gave, as its own probe.
#[derive(Debug)]
struct Collection {
    probe: String,
    objects: Vec<Value>,
    status: ProbeStatus,
    notes: Vec<String>,
    /// There was more than was read: the inventory is `truncated`.
    cut: bool,
    unreachable: bool,
    took_ms: u64,
}

impl Collection {
    fn report(&self, items: usize) -> ProbeReport {
        ProbeReport {
            id: self.probe.clone(),
            version: 1,
            status: self.status,
            items: u32::try_from(items).unwrap_or(u32::MAX),
            took_ms: self.took_ms,
            note: (!self.notes.is_empty()).then(|| self.notes.join("; ")),
        }
    }

    /// The probe failed (its items are kept as they were: nothing ages on a failed probe).
    fn fail(&mut self, why: String) {
        if matches!(self.status, ProbeStatus::Ok | ProbeStatus::Skipped) {
            self.status = ProbeStatus::Failed;
        }
        self.notes.push(why);
    }
}

/// Reads one collection of `family` as the probe `<family>.<collection>` (cluster-wide) or
/// `<family>.<collection>.namespaced` (namespace by namespace).
async fn collection(
    reader: &mut Reader<'_>,
    family: &str,
    res: &Resource,
    max: usize,
) -> Collection {
    let started = Instant::now();
    let read = reader.read(res, max, false).await;
    collected(family, res, max, read, started)
}

/// Reads the Services once for the scan (spec 080): they link the routes
/// to their workloads and judge how far each database is reachable. Where they were read whole
/// ([`map::ServicesRead`]) is kept with them, and so is their line as the probe
/// `k8s.workloads.services`, which the place carries when they were not read whole.
async fn read_services(reader: &mut Reader<'_>) -> Services {
    let started = Instant::now();
    let read = reader.read(&SERVICES, MAX_OBJECTS, true).await;
    let (whole, unlisted) = match &read {
        // A namespace not read this time: the Services the others listed judge
        // the databases, and the routes are left as they were, as after a failed list.
        Read::Listed {
            missed: Some(missed),
            ..
        } => (
            map::ServicesRead::Not,
            Some(if missed.failed.is_some() {
                Unlisted::Failed(missed.reasons().join("; "))
            } else {
                Unlisted::TimedOut
            }),
        ),
        Read::Listed { cut: true, .. } => (map::ServicesRead::Not, None),
        Read::Listed {
            reach: Reach::Cluster,
            ..
        } => (map::ServicesRead::Cluster, None),
        Read::Listed {
            reach:
                Reach::Namespaces {
                    readable,
                    listed,
                    more,
                },
            ..
        } => {
            let whole = if readable == listed && !*more {
                map::ServicesRead::Namespaces(
                    reader
                        .namespaces
                        .as_ref()
                        .map(|known| known.names.iter().cloned().collect())
                        .unwrap_or_default(),
                )
            } else {
                map::ServicesRead::Not
            };
            (whole, None)
        }
        Read::Forbidden => (map::ServicesRead::Not, Some(Unlisted::Forbidden)),
        Read::Failed { reason, .. } => (
            map::ServicesRead::Not,
            Some(Unlisted::Failed(reason.clone())),
        ),
        Read::TimedOut => (map::ServicesRead::Not, Some(Unlisted::TimedOut)),
    };
    let mut c = collected(map::P_WORKLOADS, &SERVICES, MAX_OBJECTS, read, started);
    let listed: Vec<map::Service> = c.objects.iter().filter_map(map::service).collect();
    if whole == map::ServicesRead::Not {
        c.notes
            .push("so whether the databases are reachable from outside is not known".into());
    }
    let report = c.report(listed.len());
    Services {
        listed,
        whole,
        unlisted,
        report,
    }
}

/// One collection of `family` as `read` gave it, read since `started`.
fn collected(family: &str, res: &Resource, max: usize, read: Read, started: Instant) -> Collection {
    let probe = format!("{family}.{}", res.plural);
    let mut out = Collection {
        probe: probe.clone(),
        objects: Vec::new(),
        status: ProbeStatus::Ok,
        notes: Vec::new(),
        cut: false,
        unreachable: false,
        took_ms: 0,
    };
    match read {
        Read::Listed {
            objects,
            cut,
            reach,
            missed,
        } => {
            out.objects = objects;
            if cut {
                out.cut = true;
                out.notes.push(format!(
                    "more than {max} {}: the first {max} are listed",
                    res.label
                ));
            }
            if let Reach::Namespaces {
                readable,
                listed,
                more,
            } = reach
            {
                out.probe = format!("{probe}.{NAMESPACED}");
                out.notes.push(format!(
                    "{} is not readable cluster-wide: read in {readable} of {listed} namespaces",
                    res.label
                ));
                if more {
                    out.cut = true;
                    out.notes.push(format!(
                        "only the first {MAX_NAMESPACES} namespaces Ever One works in are read"
                    ));
                }
                if readable < listed {
                    // What the namespaces it could not read hold is unknown: nothing of this
                    // collection ages until every one is readable again.
                    out.status = ProbeStatus::Failed;
                }
            }
            // A namespace of the Services not read this time says why; what the others listed is
            // kept, and the probe did not end well.
            if let Some(missed) = missed {
                out.status = if missed.failed.is_some() {
                    ProbeStatus::Failed
                } else {
                    ProbeStatus::TimedOut
                };
                out.unreachable = missed
                    .failed
                    .as_ref()
                    .is_some_and(|(_, unreachable)| *unreachable);
                out.notes.extend(missed.reasons());
            }
        }
        Read::Forbidden => {
            out.status = ProbeStatus::Skipped;
            out.notes
                .push(format!("the credential may not list {}", res.label));
        }
        Read::Failed {
            reason,
            unreachable,
        } => {
            out.status = ProbeStatus::Failed;
            out.unreachable = unreachable;
            out.notes.push(reason);
        }
        Read::TimedOut => {
            out.status = ProbeStatus::TimedOut;
            out.notes.push(TIMED_OUT.into());
        }
    }
    out.took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    out
}

/// What a scan of a cluster gave.
#[derive(Debug)]
pub(crate) struct Scanned {
    pub(crate) inventory: Inventory,
    /// Every probe that ran failed because the API server was not reached.
    pub(crate) unreachable: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Whether the request asks for the family `family` (or one of its collections).
fn wants(request: &ScanRequest, family: &str) -> bool {
    request.probes.is_empty()
        || request.probes.iter().any(|p| {
            p == family
                || p.strip_prefix(family)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
}

/// Scans a cluster through `client`: every collection, mapped, linked and noted.
#[allow(
    clippy::too_many_lines,
    reason = "one block per family, in the order of the table above"
)]
pub(crate) async fn scan_cluster(client: &Client, place: &Place, request: &ScanRequest) -> Scanned {
    let scanned_at_ms = now_ms();
    let started = Instant::now();
    let budget = request
        .budget_ms
        .map_or(DEFAULT_BUDGET, Duration::from_millis)
        .min(MAX_BUDGET);
    let mut reader = Reader {
        client,
        place,
        deadline: started + budget,
        namespaces: None,
        unreachable: false,
    };
    let mut reports = Vec::new();
    let mut done: Vec<Collection> = Vec::new();
    let (mut workloads, mut releases, mut routes, mut jobs, mut claims) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    // The Services, read once: for every database's verdict whenever workloads are read, and for
    // the routes' links when there are routes.
    let mut services: Option<Services> = None;

    if wants(request, map::P_WORKLOADS) {
        for res in [&DEPLOYMENTS, &STATEFULSETS, &DAEMONSETS] {
            let c = collection(&mut reader, map::P_WORKLOADS, res, MAX_OBJECTS).await;
            let found: Vec<map::Workload> = c
                .objects
                .iter()
                .filter_map(|o| map::workload(res.object_kind, o))
                .map(|mut w| {
                    w.item.probe.clone_from(&c.probe);
                    w
                })
                .collect();
            reports.push(c.report(found.len()));
            workloads.extend(found);
            done.push(c);
        }
        let read = read_services(&mut reader).await;
        // Not read whole: the place says why, as the line of the probe `k8s.workloads.services`.
        if read.whole == map::ServicesRead::Not {
            reports.push(read.report.clone());
        }
        services = Some(read);
    }
    if wants(request, map::P_RELEASES) {
        let c = collection(&mut reader, map::P_RELEASES, &RELEASE_RECORDS, MAX_RECORDS).await;
        releases = map::releases(&c.objects);
        for release in &mut releases {
            release.probe.clone_from(&c.probe);
        }
        reports.push(c.report(releases.len()));
        done.push(c);
    }
    if wants(request, map::P_ROUTES) {
        let wanted: Vec<&'static Resource> = if place.serves("gateway.networking.k8s.io") {
            vec![&INGRESSES, &HTTP_ROUTES]
        } else {
            vec![&INGRESSES]
        };
        let mut read = Vec::new();
        for res in wanted {
            let c = collection(&mut reader, map::P_ROUTES, res, MAX_OBJECTS).await;
            let mapper: fn(&Value) -> Option<map::Route> = if res.object_kind == "Ingress" {
                map::ingress
            } else {
                map::http_route
            };
            let found: Vec<map::Route> = c
                .objects
                .iter()
                .filter_map(mapper)
                .map(|mut r| {
                    r.item.probe.clone_from(&c.probe);
                    r
                })
                .collect();
            read.push((c, found));
        }
        // The Services behind the routes, for their links. A Service list the credential may
        // never make leaves the routes without links (the same every scan); one that failed
        // this time would change every route's links, so the routes are left as they were and
        // their probes report the failure.
        let mut without_links = None;
        let mut not_this_time = None;
        if read.iter().any(|(_, found)| !found.is_empty()) {
            if services.is_none() {
                services = Some(read_services(&mut reader).await);
            }
            match services.as_ref().and_then(|s| s.unlisted.as_ref()) {
                None => {}
                Some(Unlisted::Forbidden) => {
                    without_links =
                        Some("services not readable: routes are not linked to workloads");
                }
                Some(Unlisted::Failed(reason)) => {
                    not_this_time = Some(format!(
                        "the Services behind the routes could not be read ({reason}); the routes are left as they were"
                    ));
                }
                Some(Unlisted::TimedOut) => {
                    not_this_time = Some(
                        "the scan's time budget ran out before the Services behind the routes were read; the routes are left as they were"
                            .to_owned(),
                    );
                }
            }
        }
        for (mut c, found) in read {
            if let Some(why) = &not_this_time {
                c.fail(why.clone());
                reports.push(c.report(0));
            } else {
                if let Some(why) = without_links {
                    c.notes.push(why.to_owned());
                }
                reports.push(c.report(found.len()));
                routes.extend(found);
            }
            done.push(c);
        }
    }
    if wants(request, map::P_JOBS) {
        let c = collection(&mut reader, map::P_JOBS, &CRON_JOBS, MAX_OBJECTS).await;
        jobs = c.objects.iter().filter_map(map::cron_job).collect();
        for job in &mut jobs {
            job.probe.clone_from(&c.probe);
        }
        reports.push(c.report(jobs.len()));
        done.push(c);
    }
    if wants(request, map::P_CLAIMS) {
        let c = collection(&mut reader, map::P_CLAIMS, &CLAIMS, MAX_OBJECTS).await;
        claims = c.objects.iter().filter_map(map::claim).collect();
        for claim in &mut claims {
            claim.probe.clone_from(&c.probe);
        }
        reports.push(c.report(claims.len()));
        done.push(c);
    }

    // A database whose Services were not read whole is `unknown`, never `private`.
    let (services, whole) = services.map_or_else(
        || (Vec::new(), map::ServicesRead::Not),
        |s| (s.listed, s.whole),
    );
    let mut items = map::assemble(workloads, releases, routes, &services, &whole, jobs, claims);
    ever_one_probe_roles::notes::Notes::new().refine(&mut items);
    let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut inventory = Inventory::assemble(scanned_at_ms, took_ms, reports, items);
    inventory.truncated |= done.iter().any(|c| c.cut);
    Scanned {
        inventory,
        unreachable: !done.is_empty() && done.iter().all(|c| c.unreachable),
    }
}

/// The kinds this source answers verbs for: its own adoptable kinds and the databases it finds.
fn answers(kind: &str) -> bool {
    matches!(kind, WORKLOAD | RELEASE | ROUTE | JOB) || kind == kinds::DATABASE
}

fn refused(e: KubeError) -> SourceError {
    match e {
        KubeError::Transport(_) => SourceError::Offline("the API server was not reached".into()),
        KubeError::Status { status, .. } => {
            SourceError::Refused(format!("the API server answered {}", status.as_u16()))
        }
        KubeError::Invalid(why) => SourceError::Invalid(why),
    }
}

/// Whether `key` was shortened to fit (`key_of` keeps the head and appends `~` and a hash).
fn shortened(key: &str) -> bool {
    key.len() == MAX_KEY && key.as_bytes().get(MAX_KEY - 17) == Some(&b'~')
}

/// One object of the collection at `collection` (`…/namespaces/<ns>/<plural>`), mapped: by its
/// name when the key carries it whole, else by listing the namespace's collection and finding
/// the item whose key is `key` (a key shortened to fit no longer carries the whole name).
async fn one(
    client: &Client,
    collection: &str,
    name: &str,
    whole: bool,
    map: impl Fn(&Value) -> Option<Item>,
    matches: &(dyn Fn(&Item) -> bool + Sync),
) -> Result<Option<Item>, SourceError> {
    if whole {
        if !plain_name(name) {
            return Err(SourceError::Unsupported(format!(
                "`{name}` is not an object name"
            )));
        }
        Ok(client
            .get(&format!("{collection}/{name}"))
            .await
            .map_err(refused)?
            .and_then(|o| map(&o)))
    } else {
        let listed = client
            .list(collection, "", MAX_OBJECTS)
            .await
            .map_err(refused)?;
        Ok(listed
            .items
            .iter()
            .filter_map(map)
            .find(|item| matches(item)))
    }
}

/// `status` of one item: the object read again, mapped as a scan maps it, within
/// [`STATUS_TIMEOUT`].
pub(crate) async fn status(client: &Client, key: &str) -> Result<Value, SourceError> {
    status_within(client, key, STATUS_TIMEOUT).await
}

/// [`status`] within `limit`.
async fn status_within(client: &Client, key: &str, limit: Duration) -> Result<Value, SourceError> {
    tokio::time::timeout(limit, status_of(client, key))
        .await
        .unwrap_or_else(|_| {
            Err(SourceError::Offline(
                "the API server did not answer in time".into(),
            ))
        })
}

async fn status_of(client: &Client, key: &str) -> Result<Value, SourceError> {
    // A database's status is the status of the workload that runs it.
    let (product, object_key) = match key.strip_prefix("database:") {
        Some(rest) => match rest.split_once('/') {
            Some((product, owner)) => (Some(product), owner),
            None => (None, rest),
        },
        None => (None, key),
    };
    let foreign = || SourceError::Unsupported(format!("`{key}` is not an item of a cluster"));
    let (kind, namespace, object_kind, name) = map::parse_key(object_key).ok_or_else(foreign)?;
    if !plain_name(namespace) {
        return Err(foreign());
    }
    let whole = !shortened(key);
    let matches = |item: &Item| match product {
        Some(product) => key_of(kinds::DATABASE, &format!("{product}/{}", item.key)) == key,
        None => item.key == key,
    };
    let item = match (kind, object_kind) {
        (WORKLOAD, "Deployment" | "StatefulSet" | "DaemonSet") => {
            let res = [&DEPLOYMENTS, &STATEFULSETS, &DAEMONSETS]
                .into_iter()
                .find(|r| r.object_kind == object_kind)
                .ok_or_else(foreign)?;
            one(
                client,
                &format!("{}/namespaces/{namespace}/{}", res.base, res.plural),
                name,
                whole,
                |o| map::workload(object_kind, o).map(|w| w.item),
                &matches,
            )
            .await?
        }
        (JOB, _) if !whole || object_kind.is_empty() => {
            // A job's key has no kind part: what `parse_key` took for one is the name's head.
            let name = if object_kind.is_empty() { name } else { "" };
            one(
                client,
                &format!("/apis/batch/v1/namespaces/{namespace}/cronjobs"),
                name,
                whole,
                map::cron_job,
                &matches,
            )
            .await?
        }
        (ROUTE, "ingress") => {
            one(
                client,
                &format!("/apis/networking.k8s.io/v1/namespaces/{namespace}/ingresses"),
                name,
                whole,
                |o| map::ingress(o).map(|r| r.item),
                &matches,
            )
            .await?
        }
        (ROUTE, "httproute") => {
            one(
                client,
                &format!("/apis/gateway.networking.k8s.io/v1/namespaces/{namespace}/httproutes"),
                name,
                whole,
                |o| map::http_route(o).map(|r| r.item),
                &matches,
            )
            .await?
        }
        (RELEASE, "") if whole && plain_name(name) => {
            let listed = client
                .list_metadata(
                    &format!("/api/v1/namespaces/{namespace}/secrets"),
                    &format!("labelSelector=owner%3Dhelm%2Cname%3D{name}"),
                    MAX_RECORDS,
                )
                .await
                .map_err(refused)?;
            let records: Vec<Value> = listed.items.iter().map(metadata_of).collect();
            map::releases(&records).into_iter().next()
        }
        _ => return Err(foreign()),
    };
    Ok(match item {
        Some(item) => json!({
            "item": key, "state": item.state.as_str(), "attrs": item.attrs, "notes": item.notes,
        }),
        None => json!({ "item": key, "state": "gone" }),
    })
}

/// The source.
pub(crate) struct ClusterSource(pub(crate) Arc<OnceLock<Deps>>);

impl ClusterSource {
    fn deps(&self) -> Result<&Deps, SourceError> {
        self.0
            .get()
            .ok_or_else(|| SourceError::Internal("the kubernetes plugin is not started".into()))
    }
}

fn storage_failed(e: &OneError) -> SourceError {
    tracing::warn!(error = %e, "kubernetes: the attached clusters could not be read");
    SourceError::Internal("the attached clusters could not be read".into())
}

/// The workspace's active cluster `id`; another workspace's is not found.
async fn cluster_of(deps: &Deps, workspace: WorkspaceId, id: &str) -> Result<Cluster, SourceError> {
    match store::get(&deps.pool, workspace, id).await {
        Ok(cluster) if cluster.state == "active" => Ok(cluster),
        Ok(cluster) => Err(SourceError::Offline(format!(
            "the cluster is not active yet ({})",
            cluster.state
        ))),
        Err(OneError::NotFound(_)) => Err(SourceError::NotFound),
        Err(e) => Err(storage_failed(&e)),
    }
}

fn client_of(deps: &Deps, cluster: &Cluster) -> Result<Client, SourceError> {
    connection::for_cluster(deps, cluster).map_err(|e| match e {
        OneError::NotConfigured(why) => SourceError::Unsupported(why),
        OneError::Conflict(why) => SourceError::Refused(why),
        other => {
            tracing::warn!(error = %other, "kubernetes: a cluster's connection could not be made");
            SourceError::Internal("the cluster's connection could not be made".into())
        }
    })
}

/// A cluster as a place.
fn place_ref(cluster: &Cluster) -> SourceRef {
    let detail = match cluster.facts() {
        Some(facts) if !facts.version.is_empty() => format!(
            "Kubernetes {} · {} nodes ready",
            facts.version,
            facts.nodes_ready()
        ),
        _ => cluster.state.clone(),
    };
    SourceRef {
        kind: KIND.to_owned(),
        id: cluster.target_id.clone(),
        name: cluster.name.clone(),
        online: cluster.state == "active" && cluster.misses < sweep::MISSES,
        detail,
    }
}

#[async_trait]
impl DiscoverySource for ClusterSource {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn title(&self) -> &'static str {
        "Kubernetes clusters"
    }

    async fn list(&self, workspace: WorkspaceId) -> Result<Vec<SourceRef>, SourceError> {
        let deps = self.deps()?;
        let clusters = store::list(&deps.pool, workspace)
            .await
            .map_err(|e| storage_failed(&e))?;
        Ok(clusters.iter().map(place_ref).collect())
    }

    async fn scan(
        &self,
        workspace: WorkspaceId,
        id: &str,
        request: &ScanRequest,
    ) -> Result<Inventory, SourceError> {
        let deps = self.deps()?;
        let cluster = cluster_of(deps, workspace, id).await?;
        let client = client_of(deps, &cluster)?;
        let scanned = scan_cluster(&client, &Place::of(&cluster), request).await;
        if scanned.unreachable {
            return Err(SourceError::Offline(
                "the cluster's API server was not reached".into(),
            ));
        }
        Ok(scanned.inventory)
    }

    fn verbs(&self, kind: &str) -> Vec<Verb> {
        if answers(kind) {
            vec![Verb::Status]
        } else {
            Vec::new()
        }
    }

    fn verbs_note(&self, kind: &str) -> Option<&'static str> {
        answers(kind).then_some(VERBS_NOTE)
    }

    async fn act(
        &self,
        workspace: WorkspaceId,
        id: &str,
        action: &Action,
    ) -> Result<Value, SourceError> {
        if action.verb != Verb::Status {
            return Err(SourceError::Unsupported(format!(
                "{} in place: {VERBS_NOTE}",
                action.verb.as_str()
            )));
        }
        let deps = self.deps()?;
        let cluster = cluster_of(deps, workspace, id).await?;
        let client = client_of(deps, &cluster)?;
        status(&client, &action.item).await
    }
}
