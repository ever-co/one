//! `GitOps` targets (spec 028 / H07 decision 27): a repository a `GitOps` controller (Argo CD,
//! Flux, or none) applies, registered as a `gitops` target of the workspace. Ever One writes to
//! it only through the `RepoWriter` slot, naming one of the workspace's repository connections:
//! the credential stays with the connection.
//!
//! - `kubernetes.gitops_attach` checks the plan's `byo_kubernetes` feature, that the connection
//!   reads the repository and the branch exists, and (for an observer) that the observer is an
//!   active cluster of the workspace; then it registers the target and stores the row.
//! - `kubernetes.gitops_targets`, `kubernetes.gitops_target` list and show them;
//!   `kubernetes.gitops_update` changes the controller, `auto_merge` and the observer (the
//!   repository, branch, path and layout are fixed: files already proposed live there);
//!   `kubernetes.gitops_remove` forgets one (nothing is written to the repository).
//! - **Platform scope** (decision 30): staff with the `compute` scope attach a target with
//!   `scope: "platform"` (offered to workspaces through compute's offers). Its connection is one of
//!   the staff member's own workspace, which the target records. A platform `fleet-v1` target
//!   names `admin:apps` as the staff scope a placement onto it needs and the staff workspace that
//!   attached it (spec 035 decision 12: the only workspace whose databases attach into the
//!   fleet's shared cluster), and no `fleet-v1` target merges its own change requests.
//! - A `fleet-v1` target also names the store its `ExternalSecret`s read through
//!   (`external_store`, `openbao` by default) and that store's KV mount (`external_store_mount`,
//!   `kv`): the operator's statement of where an attached database's passwords are read from
//!   (spec 035 / H14).
//!
//! Proposing releases (`gitops.propose`, decision 28) comes with the target's adapter.

use ever_one_billing_api::GatedWork;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload_target::{
    Capabilities, STAFF_SCOPE_KEY, STAFF_WORKSPACE_KEY, TargetDraft, TargetHealth, TargetKind,
    TargetReport,
};
use ever_one_plugin_api::ActionContext;
use ever_one_vcs_api::{RepoRef, WriteCx};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::{Deps, store};

/// The staff scope that attaches and changes platform `GitOps` targets: compute's own for
/// platform targets (spec 024).
const PLATFORM_SCOPE: &str = "compute";
/// The staff scope a placement onto a platform `fleet-v1` target needs (decision 30): the fleet
/// holds Ever's own apps, which `admin:apps` staff register (spec 021).
const FLEET_SCOPE: &str = "admin:apps";
/// The layout of the fleet repository (spec 021).
const FLEET_V1: &str = "fleet-v1";

/// A `GitOps` target, as stored.
#[derive(Debug, Clone)]
pub(crate) struct GitopsTarget {
    pub(crate) target_id: String,
    pub(crate) workspace_id: Option<String>,
    pub(crate) name: String,
    pub(crate) connection: String,
    pub(crate) host: String,
    pub(crate) repository: String,
    pub(crate) branch: String,
    pub(crate) path: String,
    pub(crate) layout: String,
    pub(crate) controller: String,
    pub(crate) auto_merge: bool,
    pub(crate) observer_target_id: Option<String>,
    /// The workspace whose connection writes to the repository, when it is not the target's own
    /// (a platform target's: the workspace of the staff member who attached it).
    pub(crate) connection_workspace_id: Option<String>,
}

impl GitopsTarget {
    /// The workspace whose connection writes to the repository (`None` only for a platform row
    /// without one, which `attach` never writes).
    pub(crate) fn writer_workspace(&self) -> Option<WorkspaceId> {
        self.connection_workspace_id
            .as_deref()
            .or(self.workspace_id.as_deref())
            .and_then(|ws| ws.parse().ok())
    }

    /// What the API shows: never a credential (there is none here).
    pub(crate) fn view(&self) -> Value {
        json!({
            "id": self.target_id,
            "scope": if self.workspace_id.is_some() { "workspace" } else { "platform" },
            "name": self.name,
            "connection": self.connection,
            "host": self.host,
            "repository": self.repository,
            "branch": self.branch,
            "path": self.path,
            "layout": self.layout,
            "controller": self.controller,
            "auto_merge": self.auto_merge,
            "observer": self.observer_target_id,
        })
    }
}

const COLUMNS: &str = "target_id, workspace_id, name, connection, host, repository, branch, path, \
    layout, controller, auto_merge, observer_target_id, connection_workspace_id";

fn row(r: &sqlx::postgres::PgRow) -> Result<GitopsTarget, sqlx::Error> {
    Ok(GitopsTarget {
        target_id: r.try_get("target_id")?,
        workspace_id: r.try_get("workspace_id")?,
        name: r.try_get("name")?,
        connection: r.try_get("connection")?,
        host: r.try_get("host")?,
        repository: r.try_get("repository")?,
        branch: r.try_get("branch")?,
        path: r.try_get("path")?,
        layout: r.try_get("layout")?,
        controller: r.try_get("controller")?,
        auto_merge: r.try_get("auto_merge")?,
        observer_target_id: r.try_get("observer_target_id")?,
        connection_workspace_id: r.try_get("connection_workspace_id")?,
    })
}

/// One `GitOps` target by its target id (any workspace; removed ones excluded).
pub(crate) async fn by_target(
    pool: &ever_one_db::PgPool,
    target: &str,
) -> Result<Option<GitopsTarget>, OneError> {
    let found = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_kubernetes.gitops_targets
          WHERE target_id = $1 AND deleted_at IS NULL"
    )))
    .bind(target)
    .fetch_optional(pool)
    .await
    .map_err(store::pg)?;
    found.as_ref().map(row).transpose().map_err(store::pg)
}

/// The target `target` when the caller may see and change it: its own workspace's, or (staff with
/// the `compute` scope) a platform target. Anything else answers as a target that does not exist.
async fn get(deps: &Deps, cx: &ActionContext, target: &str) -> Result<GitopsTarget, OneError> {
    let missing = || OneError::not_found(format!("gitops target `{target}`"));
    let found = by_target(&deps.pool, target).await?.ok_or_else(missing)?;
    match found.workspace_id.as_deref() {
        Some(ws) if ws == cx.workspace.to_string() => Ok(found),
        Some(_) => Err(missing()),
        None => {
            deps.staff
                .require(&cx.principal, PLATFORM_SCOPE)
                .await
                .map_err(|_| missing())?;
            Ok(found)
        }
    }
}

/// The input of `kubernetes.gitops_attach`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttachInput {
    pub(crate) name: String,
    pub(crate) connection: String,
    pub(crate) host: String,
    pub(crate) repository: String,
    #[serde(default)]
    pub(crate) branch: Option<String>,
    #[serde(default)]
    pub(crate) path: Option<String>,
    #[serde(default)]
    pub(crate) layout: Option<String>,
    #[serde(default)]
    pub(crate) controller: Option<String>,
    #[serde(default)]
    pub(crate) auto_merge: bool,
    #[serde(default)]
    pub(crate) observer: Option<String>,
    /// `workspace` (the default) or `platform` (staff, decision 30).
    #[serde(default)]
    pub(crate) scope: Option<String>,
    /// The `ClusterSecretStore` the target's `ExternalSecret`s read through (spec 035 / H14).
    #[serde(default)]
    pub(crate) external_store: Option<String>,
    /// That store's KV mount.
    #[serde(default)]
    pub(crate) external_store_mount: Option<String>,
    /// The API server's addresses as the cluster's pods reach it (`<ip>:<port>`, the `kubernetes`
    /// `EndpointSlice` in `default`), for the policy of an operator's instances when
    /// no observer cluster can be read.
    #[serde(default)]
    pub(crate) api_server_addresses: Option<Vec<String>>,
}

/// The target config key of the layout its files are written in.
pub(crate) use ever_one_deploy_api::workload_target::LAYOUT_KEY;
/// The target config key of the API server's addresses.
pub(crate) const API_SERVER_ADDRESSES_KEY: &str = "api_server_addresses";

/// The target config key of a `GitOps` target's `ClusterSecretStore`.
pub(crate) const EXTERNAL_STORE_KEY: &str = "external_store";
/// The target config key of that store's KV mount.
pub(crate) const EXTERNAL_STORE_MOUNT_KEY: &str = "external_store_mount";
/// The fleet's store (spec 021's `ExternalSecret`s read through it).
pub(crate) const DEFAULT_EXTERNAL_STORE: &str = "openbao";
/// The fleet store's KV mount.
pub(crate) const DEFAULT_EXTERNAL_STORE_MOUNT: &str = "kv";

impl AttachInput {
    fn platform(&self) -> bool {
        self.scope.as_deref() == Some("platform")
    }
}

/// Decision 30 and Q-H07-3: a `fleet-v1` target's change requests are merged by a person, never
/// by Ever One (the merge is the fleet's live change, claimed first).
fn auto_merge_refused() -> OneError {
    OneError::invalid(
        "auto-merge-refused: a `fleet-v1` target's change requests are merged by a person (the merge is the fleet's live change)",
    )
}

/// A platform target has no observer yet: an observer is a workspace's attached cluster.
fn platform_observer_refused() -> OneError {
    OneError::invalid(
        "invalid-input: a platform target has no observer yet (an observer is a workspace's cluster)",
    )
}

fn name_ok(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A path under the repository: relative, no `..`, no empty segment.
fn path_ok(path: &str) -> bool {
    path.is_empty()
        || (path.len() <= 200
            && !path.starts_with('/')
            && path
                .split('/')
                .all(|seg| !seg.is_empty() && seg != "." && seg != ".."))
}

fn check(input: &AttachInput) -> Result<(), OneError> {
    if !name_ok(&input.name) {
        return Err(OneError::invalid(
            "invalid-input: a target's name is 1 to 63 lowercase letters, digits and hyphens, starting with a letter",
        ));
    }
    let repo_ok = input.repository.split_once('/').is_some_and(|(o, n)| {
        !o.is_empty() && !n.is_empty() && !n.contains('/') && input.repository.len() <= 200
    });
    if !repo_ok {
        return Err(OneError::invalid(
            "invalid-input: `repository` is `owner/name`",
        ));
    }
    if !path_ok(input.path.as_deref().unwrap_or("")) {
        return Err(OneError::invalid(
            "invalid-input: `path` is relative to the repository's root, without `..`",
        ));
    }
    if !matches!(input.layout.as_deref(), None | Some("flat" | "fleet-v1")) {
        return Err(OneError::invalid(
            "invalid-input: `layout` is `flat` or `fleet-v1`",
        ));
    }
    if !matches!(
        input.controller.as_deref(),
        None | Some("argocd" | "flux" | "none")
    ) {
        return Err(OneError::invalid(
            "invalid-input: `controller` is `argocd`, `flux` or `none`",
        ));
    }
    if !matches!(
        input.scope.as_deref(),
        None | Some("workspace" | "platform")
    ) {
        return Err(OneError::invalid(
            "invalid-input: `scope` is `workspace` or `platform`",
        ));
    }
    if input.auto_merge && input.layout.as_deref() == Some(FLEET_V1) {
        return Err(auto_merge_refused());
    }
    if input.platform() && input.observer.is_some() {
        return Err(platform_observer_refused());
    }
    check_settings(input)
}

/// The store a target's `ExternalSecret`s read through, and the API server's addresses, as
/// the operator states them.
fn check_settings(input: &AttachInput) -> Result<(), OneError> {
    if !input.external_store.as_deref().is_none_or(name_ok) {
        return Err(OneError::invalid(
            "invalid-input: `external_store` is a `ClusterSecretStore`'s name",
        ));
    }
    let mount_ok = |m: &str| {
        (1..=100).contains(&m.len())
            && m.split('/').all(|seg| {
                !seg.is_empty()
                    && seg
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            })
    };
    if !input.external_store_mount.as_deref().is_none_or(mount_ok) {
        return Err(OneError::invalid(
            "invalid-input: `external_store_mount` is a KV mount's path (letters, digits, `-`, `_`, `/`)",
        ));
    }
    if let Some(addresses) = &input.api_server_addresses
        && (addresses.is_empty()
            || addresses.len() > 16
            || addresses.iter().any(|a| api_address(a).is_none()))
    {
        return Err(OneError::invalid(
            "invalid-input: `api_server_addresses` is 1 to 16 `<ip>:<port>` (`10.0.0.1:6443`, `[fd00::1]:6443`)",
        ));
    }
    Ok(())
}

/// An API server address, `<ip>:<port>` (an IPv6 address in brackets), as `(ip, port)`.
pub(crate) fn api_address(text: &str) -> Option<(String, u16)> {
    let parsed: std::net::SocketAddr = text.parse().ok()?;
    (parsed.port() != 0).then(|| (parsed.ip().to_string(), parsed.port()))
}

/// Who may attach: staff with the `compute` scope for a platform target (it is the platform's:
/// no workspace's plan is asked), otherwise a workspace whose plan has bring-your-own Kubernetes.
async fn may_attach(deps: &Deps, cx: &ActionContext, platform: bool) -> Result<(), OneError> {
    if platform {
        deps.staff.require(&cx.principal, PLATFORM_SCOPE).await
    } else {
        deps.gates
            .check(cx.workspace, GatedWork::ByoKubernetes)
            .await
    }
}

/// That the selected workspace connection reads the repository and that it has `branch`.
async fn reads(
    deps: &Deps,
    workspace: WorkspaceId,
    connection: &str,
    host: &str,
    repository: &str,
    branch: &str,
) -> Result<(), OneError> {
    let (owner, name) = repository.split_once('/').unwrap_or_default();
    let repo = RepoRef {
        host: host.to_owned(),
        owner: owner.to_owned(),
        repo: name.to_owned(),
    };
    let wcx = WriteCx {
        workspace,
        connection: connection.to_owned(),
    };
    let writer = deps.writer.provider()?;
    if writer.default_branch(&wcx, &repo).await?.is_none() {
        return Err(OneError::invalid(format!(
            "no-repository: the connection does not read `{repository}`"
        )));
    }
    if writer.resolve_ref(&wcx, &repo, branch).await?.is_none() {
        return Err(OneError::invalid(format!(
            "no-branch: `{repository}` has no branch `{branch}`"
        )));
    }
    Ok(())
}

/// Branch reachability is separate from the controller and workload health.
async fn report_health(deps: &Deps, target: &str, health: TargetHealth) -> Result<(), OneError> {
    deps.directory
        .report(target, TargetReport::new(health, Capabilities::default()))
        .await
}

/// The directory row's settings: the repository, branch and layout, the store its
/// `ExternalSecret`s read through, the API server's addresses when stated, and on the
/// platform's `fleet-v1` target its staff scope and workspace.
fn target_config(input: &AttachInput, branch: &str, layout: &str, cx: &ActionContext) -> Value {
    let mut config = json!({ "repository": input.repository, "branch": branch });
    config[LAYOUT_KEY] = json!(layout);
    // The store the target's `ExternalSecret`s read through, as the operator states it.
    // The keys avoid the word `secret`: a target's settings refuse a key that names one.
    config[EXTERNAL_STORE_KEY] = json!(
        input
            .external_store
            .as_deref()
            .unwrap_or(DEFAULT_EXTERNAL_STORE)
    );
    config[EXTERNAL_STORE_MOUNT_KEY] = json!(
        input
            .external_store_mount
            .as_deref()
            .unwrap_or(DEFAULT_EXTERNAL_STORE_MOUNT)
    );
    if let Some(addresses) = &input.api_server_addresses {
        config[API_SERVER_ADDRESSES_KEY] = json!(addresses);
    }
    if layout == FLEET_V1 && input.platform() {
        config[STAFF_SCOPE_KEY] = json!(FLEET_SCOPE);
        // Spec 035 decision 12: the fleet's shared database cluster takes `attach` only from it.
        config[STAFF_WORKSPACE_KEY] = json!(cx.workspace.to_string());
    }
    config
}

pub(crate) async fn attach(
    deps: &Deps,
    cx: &ActionContext,
    input: AttachInput,
) -> Result<Value, OneError> {
    check(&input)?;
    let platform = input.platform();
    may_attach(deps, cx, platform).await?;
    let branch = input.branch.clone().unwrap_or_else(|| "main".to_owned());
    reads(
        deps,
        cx.workspace,
        &input.connection,
        &input.host,
        &input.repository,
        &branch,
    )
    .await?;
    if let Some(observer) = &input.observer {
        let found = store::get(&deps.pool, cx.workspace, observer).await?;
        if found.state != "active" {
            return Err(OneError::invalid(format!(
                "observer-not-active: the cluster `{}` is {}",
                found.name, found.state
            )));
        }
    }
    let layout = input.layout.clone().unwrap_or_else(|| "flat".to_owned());
    let workspace = (!platform).then_some(cx.workspace);
    let mut draft = TargetDraft::new(workspace, TargetKind::Gitops, input.name.clone());
    draft.config = target_config(&input, &branch, &layout, cx);
    draft.capabilities = Capabilities::default();
    draft.created_by = cx.principal.account();
    let target = deps.directory.create(draft).await?;
    let stored = GitopsTarget {
        target_id: target.clone(),
        workspace_id: workspace.map(|ws| ws.to_string()),
        name: input.name,
        connection: input.connection,
        host: input.host,
        repository: input.repository,
        branch,
        path: input.path.unwrap_or_default(),
        layout,
        controller: input.controller.unwrap_or_else(|| "none".to_owned()),
        auto_merge: input.auto_merge,
        observer_target_id: input.observer,
        connection_workspace_id: platform.then(|| cx.workspace.to_string()),
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let inserted = sqlx::query(
        "INSERT INTO p_kubernetes.gitops_targets
            (target_id, workspace_id, name, connection, host, repository, branch, path, layout,
             controller, auto_merge, observer_target_id, created_by, connection_workspace_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT DO NOTHING",
    )
    .bind(&stored.target_id)
    .bind(&stored.workspace_id)
    .bind(&stored.name)
    .bind(&stored.connection)
    .bind(&stored.host)
    .bind(&stored.repository)
    .bind(&stored.branch)
    .bind(&stored.path)
    .bind(&stored.layout)
    .bind(&stored.controller)
    .bind(stored.auto_merge)
    .bind(&stored.observer_target_id)
    .bind(cx.principal.account().map(|a| a.to_string()))
    .bind(&stored.connection_workspace_id)
    .execute(&mut *tx)
    .await
    .map_err(store::pg)?;
    if inserted.rows_affected() == 0 {
        return Err(OneError::conflict(format!(
            "name-taken: {} has a GitOps target named `{}`",
            if platform {
                "the platform"
            } else {
                "the workspace"
            },
            stored.name
        )));
    }
    store::audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "kubernetes.gitops_attached",
        &stored.target_id,
        json!({ "name": stored.name, "host": stored.host, "repository": stored.repository,
                "branch": stored.branch, "layout": stored.layout, "controller": stored.controller,
                "scope": if platform { "platform" } else { "workspace" } }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    // The target is the repository branch we read above. This says nothing about whether
    // a proposal has been merged or the workloads are running on the observer.
    report_health(deps, &stored.target_id, TargetHealth::Healthy).await?;
    Ok(stored.view())
}

/// `kubernetes.gitops_targets`: the workspace's, or (`scope: "platform"`, staff) the platform's.
pub(crate) async fn list(
    deps: &Deps,
    cx: &ActionContext,
    scope: Option<&str>,
) -> Result<Value, OneError> {
    let platform = match scope {
        None | Some("workspace") => false,
        Some("platform") => {
            deps.staff.require(&cx.principal, PLATFORM_SCOPE).await?;
            true
        }
        Some(_) => {
            return Err(OneError::invalid(
                "invalid-input: `scope` is `workspace` or `platform`",
            ));
        }
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_kubernetes.gitops_targets
          WHERE workspace_id IS NOT DISTINCT FROM $1 AND deleted_at IS NULL ORDER BY name"
    )))
    .bind((!platform).then(|| cx.workspace.to_string()))
    .fetch_all(&deps.pool)
    .await
    .map_err(store::pg)?;
    let targets = rows
        .iter()
        .map(row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(store::pg)?;
    Ok(json!({ "targets": targets.iter().map(GitopsTarget::view).collect::<Vec<_>>() }))
}

/// `kubernetes.gitops_target`.
pub(crate) async fn show(deps: &Deps, cx: &ActionContext, target: &str) -> Result<Value, OneError> {
    Ok(get(deps, cx, target).await?.view())
}

/// The input of `kubernetes.gitops_update`: only what is given changes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateInput {
    pub(crate) target: String,
    #[serde(default)]
    pub(crate) controller: Option<String>,
    #[serde(default)]
    pub(crate) auto_merge: Option<bool>,
    /// An attached cluster (`tgt_…`); `""` stops observing.
    #[serde(default)]
    pub(crate) observer: Option<String>,
}

/// `kubernetes.gitops_update`. The repository, branch, path and layout are not settings: the
/// files a release proposed live there, so moving them would leave them behind;
/// a new target is attached instead.
pub(crate) async fn update(
    deps: &Deps,
    cx: &ActionContext,
    input: UpdateInput,
) -> Result<Value, OneError> {
    let mut found = get(deps, cx, &input.target).await?;
    if let Some(controller) = &input.controller {
        if !matches!(controller.as_str(), "argocd" | "flux" | "none") {
            return Err(OneError::invalid(
                "invalid-input: `controller` is `argocd`, `flux` or `none`",
            ));
        }
        found.controller.clone_from(controller);
    }
    if let Some(auto_merge) = input.auto_merge {
        if auto_merge && found.layout == FLEET_V1 {
            return Err(auto_merge_refused());
        }
        found.auto_merge = auto_merge;
    }
    match input.observer.as_deref() {
        None => {}
        Some("") => found.observer_target_id = None,
        Some(_) if found.workspace_id.is_none() => return Err(platform_observer_refused()),
        Some(observer) => {
            let cluster = store::get(&deps.pool, cx.workspace, observer).await?;
            if cluster.state != "active" {
                return Err(OneError::invalid(format!(
                    "observer-not-active: the cluster `{}` is {}",
                    cluster.name, cluster.state
                )));
            }
            found.observer_target_id = Some(observer.to_owned());
        }
    }
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    sqlx::query(
        "UPDATE p_kubernetes.gitops_targets
            SET controller = $2, auto_merge = $3, observer_target_id = $4
          WHERE target_id = $1 AND deleted_at IS NULL",
    )
    .bind(&found.target_id)
    .bind(&found.controller)
    .bind(found.auto_merge)
    .bind(&found.observer_target_id)
    .execute(&mut *tx)
    .await
    .map_err(store::pg)?;
    store::audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "kubernetes.gitops_updated",
        &found.target_id,
        json!({ "controller": found.controller, "auto_merge": found.auto_merge,
                "observer": found.observer_target_id }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    // An explicit workspace update also refreshes older targets attached before health
    // reporting. Disabling auto-merge must still work when the repository is unavailable.
    if found.workspace_id.is_some() {
        let health = match reads(
            deps,
            cx.workspace,
            &found.connection,
            &found.host,
            &found.repository,
            &found.branch,
        )
        .await
        {
            Ok(()) => TargetHealth::Healthy,
            Err(OneError::Upstream { .. } | OneError::TooMany(_)) => TargetHealth::Unreachable,
            Err(_) => TargetHealth::Degraded,
        };
        report_health(deps, &found.target_id, health).await?;
    }
    Ok(found.view())
}

/// `kubernetes.gitops_remove`: the target leaves the registry and every list; nothing is written
/// to the repository.
pub(crate) async fn remove(
    deps: &Deps,
    cx: &ActionContext,
    target: &str,
) -> Result<Value, OneError> {
    let found = get(deps, cx, target).await?;
    deps.directory.remove(&found.target_id).await?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    sqlx::query(
        "UPDATE p_kubernetes.gitops_targets SET deleted_at = now()
          WHERE target_id = $1 AND deleted_at IS NULL",
    )
    .bind(&found.target_id)
    .execute(&mut *tx)
    .await
    .map_err(store::pg)?;
    store::audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "kubernetes.gitops_removed",
        &found.target_id,
        json!({ "name": found.name }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(json!({ "id": found.target_id, "removed": true }))
}

#[cfg(test)]
mod tests {
    use super::{AttachInput, check, path_ok};

    fn input(repository: &str, path: Option<&str>) -> AttachInput {
        AttachInput {
            name: "fleet".into(),
            connection: "con_x".into(),
            host: "fake".into(),
            repository: repository.into(),
            branch: None,
            path: path.map(str::to_owned),
            layout: None,
            controller: None,
            auto_merge: false,
            observer: None,
            scope: None,
            external_store: None,
            external_store_mount: None,
            api_server_addresses: None,
        }
    }

    /// A target names its store by a `ClusterSecretStore`'s name and a KV mount's path,
    /// and the API server's addresses as `<ip>:<port>`.
    #[test]
    fn a_target_names_its_external_store_and_api_server() {
        let mut fleet = input("acme/k8s-gitops", None);
        fleet.layout = Some("fleet-v1".into());
        fleet.external_store = Some("fleet-store".into());
        fleet.external_store_mount = Some("kv/fleet".into());
        assert!(check(&fleet).is_ok());
        let mut flat = input("acme/deploy", None);
        flat.external_store = Some("openbao".into());
        flat.api_server_addresses = Some(vec!["10.0.0.1:6443".into(), "[fd00::1]:443".into()]);
        assert!(check(&flat).is_ok());
        for (store, mount, api) in [
            (Some("Bad Store"), None, None),
            (None, Some("kv/../x"), None),
            (None, Some(""), None),
            (None, None, Some(vec![])),
            (None, None, Some(vec!["api.example:6443".to_owned()])),
            (None, None, Some(vec!["10.0.0.1".to_owned()])),
            (None, None, Some(vec!["10.0.0.1:0".to_owned()])),
        ] {
            let mut bad = flat.clone();
            bad.external_store = store.map(str::to_owned);
            bad.external_store_mount = mount.map(str::to_owned);
            bad.api_server_addresses = api.clone();
            assert!(check(&bad).is_err(), "{store:?} {mount:?} {api:?}");
        }
        assert_eq!(
            super::api_address("[fd00::1]:443"),
            Some(("fd00::1".to_owned(), 443))
        );
    }

    #[test]
    fn a_target_names_a_repository_and_a_path_under_it() {
        assert!(check(&input("acme/k8s-gitops", Some("apps"))).is_ok());
        assert!(check(&input("acme", None)).is_err(), "owner/name");
        assert!(check(&input("acme/a/b", None)).is_err());
        for bad in ["/abs", "a/../b", "a//b", "."] {
            assert!(!path_ok(bad), "{bad}");
        }
        assert!(path_ok("") && path_ok("clusters/prod"));
    }

    /// Decision 30 and Q-H07-3: no `fleet-v1` target merges its own change requests (a `flat`
    /// one may: the control); a platform target names no observer yet; the scope is one of two.
    #[test]
    fn a_fleet_target_never_auto_merges_and_a_platform_one_has_no_observer() {
        let mut fleet = input("acme/k8s-gitops", None);
        fleet.layout = Some("fleet-v1".into());
        fleet.auto_merge = true;
        let refused = check(&fleet).unwrap_err().to_string();
        assert!(refused.contains("auto-merge-refused"), "{refused}");
        fleet.auto_merge = false;
        assert!(check(&fleet).is_ok());

        let mut flat = input("acme/deploy", None);
        flat.auto_merge = true;
        assert!(check(&flat).is_ok(), "a workspace's opt-in");

        let mut platform = input("acme/k8s-gitops", None);
        platform.scope = Some("platform".into());
        assert!(check(&platform).is_ok());
        platform.observer = Some("tgt_x".into());
        assert!(
            check(&platform).is_err(),
            "no observer on a platform target yet"
        );
        platform.observer = None;
        platform.scope = Some("everyone".into());
        assert!(check(&platform).is_err(), "`workspace` or `platform`");
    }
}
