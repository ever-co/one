//! Attaching a cluster (spec 028 / H07 decisions 4–9; plan §4 `kubernetes.attach`).
//!
//! The action checks everything it can without the cluster: the plan (`byo_kubernetes`), the
//! kubeconfig's shape, the API server's address. It registers the target, stores the cluster
//! with its credential sealed and starts the program **in one transaction**; the program does
//! the outbound work, step by step:
//!
//! `connect` (the API server answers `/version`) → `validate` (the version window and the
//! published RBAC; a person is asked when something is missing, and the program goes on when
//! they signal `wake` or validate again) → `discover` → `activate` (the target registry gets the
//! cluster's health, capabilities and capacity; the cluster turns `active`).

use std::time::Duration;

use async_trait::async_trait;
use ever_one_billing_api::GatedWork;
use ever_one_core::{OneError, PendingEvent};
use ever_one_deploy_api::workload_target::{TargetDraft, TargetHealth, TargetKind, TargetReport};
use ever_one_k8s_apply::KubeError;
use ever_one_k8s_apply::kubeconfig::parse_hardened;
use ever_one_plugin_api::ActionContext;
use ever_one_programs::{
    CANCEL, Flow, Program, SignalSpec, Spec, StepCx, StepError, StepResult, WAKE,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rbac::Scope;
use crate::store::{self, Cluster};
use crate::{Deps, connection, discover, validate};

/// The permission that attaches, validates and wakes an attach.
pub(crate) const MANAGE: &str = "kubernetes:manage";

/// The most namespaces a person may prepare for one cluster.
const MAX_NAMESPACES: usize = 50;

/// What `kubernetes.attach` takes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttachInput {
    pub(crate) name: String,
    #[serde(default = "token_mode")]
    pub(crate) mode: String,
    #[serde(default)]
    pub(crate) kubeconfig: Option<String>,
    #[serde(default)]
    pub(crate) context: Option<String>,
    #[serde(default)]
    pub(crate) namespace_scope: Option<String>,
    #[serde(default)]
    pub(crate) namespaces: Vec<String>,
}

fn token_mode() -> String {
    "token".to_owned()
}

fn is_dns_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The namespace scope and namespaces of an input, checked.
pub(crate) fn scope_of(
    scope: Option<&str>,
    namespaces: &[String],
) -> Result<(&'static str, Vec<String>), OneError> {
    match scope.unwrap_or("managed") {
        "managed" if namespaces.is_empty() => Ok(("managed", Vec::new())),
        "managed" => Err(OneError::invalid(
            "invalid-input: `namespaces` are named only with `namespace_scope: precreated`",
        )),
        "precreated" => {
            if namespaces.is_empty() || namespaces.len() > MAX_NAMESPACES {
                return Err(OneError::invalid(format!(
                    "invalid-input: a precreated scope names 1 to {MAX_NAMESPACES} namespaces"
                )));
            }
            if let Some(bad) = namespaces.iter().find(|n| !is_dns_label(n)) {
                return Err(OneError::invalid(format!(
                    "invalid-input: `{bad}` is not a namespace name"
                )));
            }
            let mut out = namespaces.to_vec();
            out.sort();
            out.dedup();
            Ok(("precreated", out))
        }
        other => Err(OneError::invalid(format!(
            "invalid-input: unknown namespace scope `{other}` (managed or precreated)"
        ))),
    }
}

/// The RBAC scope of a cluster's namespace scope.
pub(crate) fn rbac_scope(namespace_scope: &str) -> Scope {
    if namespace_scope == "precreated" {
        Scope::Namespaces
    } else {
        Scope::Cluster
    }
}

/// `kubernetes.attach`.
pub(crate) async fn attach(
    deps: &Deps,
    cx: &ActionContext,
    input: AttachInput,
) -> Result<Value, OneError> {
    match input.mode.as_str() {
        "token" => {}
        "agent" => {
            return Err(OneError::NotConfigured(
                "unsupported-mode: agent mode needs the cluster agent and its link, which this build does not have yet; attach with a kubeconfig (`mode: token`)".into(),
            ));
        }
        "in-cluster" => {
            return Err(OneError::NotConfigured(
                "unsupported-mode: in-cluster mode is for the installation's own cluster and is not offered here".into(),
            ));
        }
        other => {
            return Err(OneError::invalid(format!(
                "invalid-input: unknown mode `{other}` (agent, token or in-cluster)"
            )));
        }
    }
    if !is_dns_label(&input.name) {
        return Err(OneError::invalid(
            "invalid-input: a cluster's name is 1 to 63 lowercase letters, digits and hyphens, starting with a letter",
        ));
    }
    let (scope, namespaces) = scope_of(input.namespace_scope.as_deref(), &input.namespaces)?;
    // R120: bringing a cluster needs the plan's `byo_kubernetes` feature (A-H07-16).
    deps.gates
        .check(cx.workspace, GatedWork::ByoKubernetes)
        .await?;
    let text = input
        .kubeconfig
        .as_deref()
        .ok_or_else(|| OneError::invalid("invalid-input: token mode needs `kubeconfig`"))?;
    let access = parse_hardened(text, input.context.as_deref())
        .map_err(|refusal| OneError::invalid(format!("refused-kubeconfig: {refusal}")))?;
    let pinned = connection::pin(&access, deps.settings.allow_private_api_servers).await?;
    let (credential_kind, credential) = connection::stored_credential(&access.credential);

    let mut draft = TargetDraft::new(Some(cx.workspace), TargetKind::Kubernetes, &input.name);
    draft.config = json!({ "mode": "token", "api_server": pinned.server });
    draft.created_by = cx.principal.account();
    let target = deps.directory.create(draft).await?;
    if store::by_target(&deps.pool, &target).await?.is_some() {
        return Err(OneError::conflict(format!(
            "name-taken: a cluster named `{}` is attached already",
            input.name
        )));
    }
    let sealed = deps
        .sealer
        .seal_str(&credential, &store::credential_aad(&target))
        .map_err(OneError::internal)?;

    let written = store_attach(
        deps,
        cx,
        &Stored {
            target: &target,
            name: &input.name,
            pinned: &pinned,
            credential_kind: &credential_kind,
            sealed: &sealed,
            scope,
            namespaces: &namespaces,
        },
    )
    .await;
    let program = match written {
        Ok(program) => program,
        Err(e) => {
            // Nothing of the cluster was stored: take the target back out of the registry.
            if let Err(cleanup) = deps.directory.remove(&target).await {
                tracing::warn!(%target, error = %cleanup, "kubernetes: an attach left its target behind");
            }
            return Err(e);
        }
    };
    let cluster = store::get(&deps.pool, cx.workspace, &target).await?;
    let mut view = cluster.view();
    view["program"] = json!(program);
    Ok(view)
}

/// What one attach stores.
struct Stored<'a> {
    target: &'a str,
    name: &'a str,
    pinned: &'a connection::Pinned,
    credential_kind: &'a str,
    sealed: &'a str,
    scope: &'a str,
    namespaces: &'a [String],
}

/// Writes the cluster, its audit row, its event and its attach program in one transaction;
/// answers the program's id.
async fn store_attach(
    deps: &Deps,
    cx: &ActionContext,
    stored: &Stored<'_>,
) -> Result<Option<String>, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::insert(
        &mut tx,
        &store::NewCluster {
            target_id: stored.target,
            workspace: cx.workspace,
            name: stored.name,
            access: stored.pinned,
            credential_kind: stored.credential_kind,
            credential_sealed: stored.sealed,
            namespace_scope: stored.scope,
            namespaces: stored.namespaces,
            created_by: cx.principal.account().map(|a| a.to_string()),
        },
    )
    .await?;
    store::audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "kubernetes.cluster_attached",
        stored.target,
        json!({ "name": stored.name, "mode": "token", "api_server": stored.pinned.server,
                "namespace_scope": stored.scope, "credential": stored.credential_kind }),
    )
    .await?;
    let program = match &deps.programs {
        Some(programs) => Some(
            programs
                .start::<Attach>(
                    &mut tx,
                    Some(stored.target),
                    &AttachState {
                        target: stored.target.to_owned(),
                    },
                    ever_one_programs::StartOptions {
                        workspace: Some(cx.workspace),
                        created_by: cx.principal.account().map(|a| a.to_string()),
                        on_conflict: None,
                    },
                )
                .await?
                .id
                .to_string(),
        ),
        None => None,
    };
    if let Some(row) = store::by_target_in(&mut tx, stored.target).await? {
        store::announce(&mut tx, &row, "unknown").await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(program)
}

/// What the attach program remembers: the target only (never the credential).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AttachState {
    pub(crate) target: String,
}

/// `kubernetes.attach`, the program.
pub(crate) struct Attach(pub(crate) std::sync::Arc<std::sync::OnceLock<Deps>>);

const SIGNALS: &[SignalSpec] = &[
    SignalSpec::new(WAKE, MANAGE),
    SignalSpec::new(CANCEL, MANAGE),
];

/// A refusal from the cluster that a person must resolve, or one that may pass.
fn kube_step(e: &KubeError) -> StepError {
    match e.status().map(|s| s.as_u16()) {
        None => StepError::transient(format!("the API server did not answer: {e}")),
        Some(401) => StepError::needs_human(
            "the cluster refused the credential (401): replace it with `kubernetes.update`, then wake this program",
        ),
        Some(403) => StepError::needs_human(format!(
            "the credential may not read what Ever One needs ({e}); apply the RBAC from `kubernetes.rbac`, then wake this program"
        )),
        Some(code) if code >= 500 || code == 429 => StepError::transient(e.to_string()),
        Some(_) => StepError::permanent(e.to_string()),
    }
}

/// The settings' version window.
pub(crate) fn window(deps: &Deps) -> validate::Window {
    validate::Window {
        oldest: deps.settings.oldest_minor,
        newest: deps.settings.newest_minor,
    }
}

/// Validates one cluster now and stores the report; answers it.
pub(crate) async fn validate_now(
    deps: &Deps,
    cluster: &Cluster,
) -> Result<validate::Report, OneError> {
    let client = connection::for_cluster(deps, cluster)?;
    let groups = discover::groups(&client).await.map_err(OneError::from)?;
    let report = validate::validate(
        &client,
        window(deps),
        rbac_scope(&cluster.namespace_scope),
        &cluster.precreated_namespaces,
        &groups,
    )
    .await
    .map_err(OneError::from)?;
    let doc = serde_json::to_value(&report).map_err(OneError::internal)?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::set_validation(&mut tx, &cluster.target_id, &doc).await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(report)
}

/// Discovers one cluster and reports it to the target registry as `health`.
pub(crate) async fn report_discovery(
    deps: &Deps,
    cluster: &Cluster,
    facts: &discover::Facts,
    health: TargetHealth,
) -> Result<(), OneError> {
    let enforced = cluster
        .validation
        .as_ref()
        .and_then(|v| v["network_policy_enforced"].as_bool())
        .unwrap_or(false);
    let mut report = TargetReport::new(
        health,
        discover::capabilities(
            facts,
            cluster.route_api.as_deref(),
            cluster.gateway_ref.as_deref(),
            enforced,
        ),
    );
    report.capacity = discover::capacity(facts);
    deps.directory.report(&cluster.target_id, report).await
}

#[async_trait]
impl Program for Attach {
    const KIND: &'static str = "kubernetes.attach";
    type State = AttachState;

    fn spec(&self) -> Spec {
        Spec {
            group: Some("cluster-lifecycle"),
            on_conflict: ever_one_programs::OnConflict::Refuse,
            signals: SIGNALS,
            // A person has a week to fix the cluster's access; then the attach ends.
            hard_deadline: Some(Duration::from_hours(24 * 7)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut AttachState) -> StepResult {
        let deps = self
            .0
            .get()
            .ok_or_else(|| StepError::transient("the kubernetes plugin is not started"))?
            .clone();
        let Some(cluster) = store::by_target(cx.pool(), &state.target).await? else {
            return Flow::done(&json!({ "detached": true }));
        };
        match cx.label() {
            "start" => {
                let client = connection::for_cluster(&deps, &cluster)?;
                client.get("/version").await.map_err(|e| kube_step(&e))?;
                Ok(Flow::next("validate"))
            }
            "validate" => {
                let report = validate_now(&deps, &cluster).await?;
                cx.emit(PendingEvent::new(
                    store::topic(cluster.workspace_id.as_deref().unwrap_or_default()),
                    "kubernetes.cluster_changed",
                    cluster.event("unknown"),
                ));
                if report.passes() {
                    Ok(Flow::next("discover"))
                } else {
                    Err(StepError::needs_human(report.summary()))
                }
            }
            "discover" => {
                let client = connection::for_cluster(&deps, &cluster)?;
                let facts = discover::discover(&client)
                    .await
                    .map_err(|e| kube_step(&e))?;
                let doc = serde_json::to_value(&facts)?;
                let tx = cx.tx().await?;
                store::set_facts(tx, &state.target, &doc).await?;
                Ok(Flow::next("activate"))
            }
            "activate" => {
                let facts = cluster.facts().unwrap_or_default();
                report_discovery(&deps, &cluster, &facts, TargetHealth::Healthy)
                    .await
                    .map_err(|e| StepError::transient(e.to_string()))?;
                let tx = cx.tx().await?;
                store::activate(tx, &state.target).await?;
                if let Some(row) = store::by_target_in(tx, &state.target).await? {
                    store::announce(tx, &row, "healthy").await?;
                }
                cx.audit(
                    "kubernetes.cluster_activated",
                    json!({ "name": cluster.name, "version": facts.version,
                            "nodes_ready": facts.nodes_ready() }),
                )
                .await?;
                Flow::done(&json!({ "target": state.target, "version": facts.version }))
            }
            other => Err(StepError::permanent(format!(
                "kubernetes.attach has no step `{other}`"
            ))),
        }
    }
}

/// Wakes a cluster's attach program when it waits for a person (after a validation that now
/// passes). A program that is not waiting is left alone.
pub(crate) async fn wake_attach(deps: &Deps, target: &str) -> Result<(), OneError> {
    let Some(programs) = &deps.programs else {
        return Ok(());
    };
    let id: Option<String> = sqlx::query_scalar(
        "SELECT id FROM one_program WHERE kind = $1 AND subject = $2
            AND status = 'waiting' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(Attach::KIND)
    .bind(target)
    .fetch_optional(&deps.pool)
    .await
    .map_err(store::pg)?;
    let Some(id) = id else {
        return Ok(());
    };
    let id = ever_one_programs::ProgramId::parse(&id)?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    match programs.signal(&mut tx, &id, WAKE).await {
        Ok(()) => tx.commit().await.map_err(store::pg),
        // It ended in the meantime: nothing to wake.
        Err(OneError::Invalid(_)) => Ok(()),
        Err(e) => Err(e),
    }
}
